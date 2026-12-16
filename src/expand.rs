//! Events placed in time: each `VEVENT` as the instances that fall in a
//! window, with recurring series expanded (RRULE, RDATE, EXDATE), overridden
//! instances (RECURRENCE-ID) in place of the ones they replace, and every
//! instance's start and end resolved to a moment. Expanding an RRULE is the
//! `rrule` crate's; the rest is here.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

use crate::ics::{self, DateError, Event, Span, When};

/// The most occurrences one series is expanded to in a window. A window is
/// at most a few weeks, so only a rule repeating every few minutes reaches
/// it.
pub const SERIES_CAP: u16 = 2000;
/// The most periods of a rule walked to reach a window: an hourly rule
/// from 20 years before it, or a rule every minute from four months before.
pub const MAX_PERIODS: i64 = 200_000;
/// The most periods walked for all of a feed's rules together.
pub const FEED_PERIODS: i64 = 2_000_000;

/// One instance of an event.
#[derive(Debug, Clone)]
pub struct Instance<'a> {
    pub event: &'a Event,
    pub start: When,
    pub end: When,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    /// For an instance of a recurring series, the start it has in the
    /// series (its RECURRENCE-ID); `None` for a one-off event.
    pub recurrence_id: Option<When>,
}

impl Instance<'_> {
    pub fn uid(&self) -> Option<String> {
        self.event.text("UID")
    }

    /// Cancelled (`STATUS:CANCELLED`) or transparent (`TRANSP:TRANSPARENT`):
    /// the time is not taken.
    pub fn frees_its_time(&self) -> bool {
        let is = |name: &str, value: &str| {
            self.event
                .get(name)
                .is_some_and(|p| p.value.trim().eq_ignore_ascii_case(value))
        };
        is("STATUS", "CANCELLED") || is("TRANSP", "TRANSPARENT")
    }
}

#[derive(Debug, Default)]
pub struct Expanded<'a> {
    /// In order of start, then end.
    pub instances: Vec<Instance<'a>>,
    /// What could not be read, and how it was read instead, for the caller.
    pub skipped: Vec<String>,
    /// Series cut at [`SERIES_CAP`].
    pub capped: Vec<String>,
}

/// What two date values must share to name the same instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Day(NaiveDate),
    At(i64),
}

fn key(w: &When, shown: Tz) -> Key {
    match w {
        When::Date(d) => Key::Day(*d),
        _ => Key::At(w.instant(shown).timestamp()),
    }
}

/// `start` moved on by `span`: days on the wall clock, then seconds exactly.
pub fn add(start: When, span: Span) -> When {
    let days = Duration::days(span.days);
    let seconds = Duration::seconds(span.seconds);
    match start {
        When::Date(d) => When::Date(d + days + Duration::days(span.seconds.div_euclid(86_400))),
        When::Floating(n) | When::Utc(n) => start.with_naive(n + days + seconds),
        When::Zoned(n, z) => {
            let at = ics::local(&z, n + days) + seconds;
            When::Zoned(at.with_timezone(&z).naive_local(), z)
        }
    }
}

/// At most this much of a feed's own text is quoted in a note.
const QUOTED: usize = 120;

fn quoted(s: &str) -> String {
    match s.char_indices().nth(QUOTED) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

fn label(e: &Event) -> String {
    match e.text("UID") {
        Some(uid) => format!("event {}", quoted(&uid)),
        None => "an event with no UID".to_string(),
    }
}

/// A date property's value, noting a zone it could not read.
fn read_when(e: &Event, name: &str, skipped: &mut Vec<String>) -> Option<Result<When, String>> {
    let p = e.get(name)?;
    let (value, note) = ics::when(&p.value, p.param("TZID"));
    if let Some(DateError::UnknownZone(z)) = note {
        skipped.push(format!(
            "{}: {name} names time zone {:?}, which is not an IANA name; read as floating",
            label(e),
            quoted(&z)
        ));
    }
    Some(value.map_err(|_| format!("{}: {name} {:?} is not a date", label(e), quoted(&p.value))))
}

/// How long each instance lasts: DTEND less DTSTART, else DURATION, else a
/// day for an all-day event and nothing for a timed one.
fn span_of(e: &Event, start: &When, shown: Tz, skipped: &mut Vec<String>) -> Span {
    match read_when(e, "DTEND", skipped) {
        Some(Ok(end)) => {
            let span = match (start, end) {
                (When::Date(s), When::Date(t)) => Span {
                    days: (t - *s).num_days(),
                    seconds: 0,
                },
                _ => Span {
                    days: 0,
                    seconds: (end.instant(shown) - start.instant(shown)).num_seconds(),
                },
            };
            if span.days < 0 || span.seconds < 0 {
                skipped.push(format!(
                    "{}: DTEND is before DTSTART; read as ending when it starts",
                    label(e)
                ));
                return Span::default();
            }
            return span;
        }
        Some(Err(m)) => skipped.push(format!("{m}; read as having no end")),
        None => {}
    }
    if let Some(p) = e.get("DURATION") {
        match ics::duration(&p.value) {
            Some(s) if s.days >= 0 && s.seconds >= 0 => return s,
            _ => skipped.push(format!(
                "{}: DURATION {:?} is not a duration; ignored",
                label(e),
                quoted(&p.value)
            )),
        }
    }
    if start.is_date() {
        Span {
            days: 1,
            seconds: 0,
        }
    } else {
        Span::default()
    }
}

fn overlaps(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    window: (DateTime<Utc>, DateTime<Utc>),
) -> bool {
    if end > start {
        start < window.1 && end > window.0
    } else {
        start >= window.0 && start < window.1
    }
}

/// The RRULE's occurrences from `range.0` to `range.1`, and whether
/// [`SERIES_CAP`] cut them short. A date or floating series is expanded on
/// the wall clock, a zoned one in its zone, so its occurrences keep their
/// local time across a DST change.
fn rule_occurrences(
    rule: &str,
    start: When,
    range: (DateTime<Utc>, DateTime<Utc>),
    shown: Tz,
    budget: &mut i64,
) -> Result<(Vec<When>, bool), String> {
    let carrier = match start {
        When::Zoned(_, z) => rrule::Tz::Tz(z),
        _ => rrule::Tz::UTC,
    };
    let dt_start = match start {
        When::Zoned(n, z) => ics::local(&z, n).with_timezone(&carrier),
        _ => rrule::Tz::UTC.from_utc_datetime(&start.naive()),
    };
    // On the wall clock a moment is its local reading in the zone shown.
    let on_carrier = |at: DateTime<Utc>| match start {
        When::Zoned(..) => at.with_timezone(&carrier),
        When::Utc(_) => at.with_timezone(&rrule::Tz::UTC),
        _ => rrule::Tz::UTC.from_utc_datetime(&at.with_timezone(&shown).naive_local()),
    };

    let rule = rule.trim();
    let rule = rule
        .strip_prefix("RRULE:")
        .or_else(|| rule.strip_prefix("rrule:"))
        .unwrap_or(rule);
    let mut parts = Vec::new();
    let mut until = None;
    for part in rule.split(';').filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            Some((k, v)) if k.eq_ignore_ascii_case("UNTIL") => until = Some(v.to_string()),
            _ => parts.push(part),
        }
    }
    let mut parsed: rrule::RRule<rrule::Unvalidated> =
        parts.join(";").parse().map_err(|e: rrule::RRuleError| {
            format!(
                "RRULE is not one calendar-review reads ({})",
                quoted(&e.to_string())
            )
        })?;
    // UNTIL is read here rather than by the crate, which wants it in UTC for a
    // zoned start and refuses the date or local time many feeds write.
    if let Some(u) = until {
        let (value, _) = ics::when(&u, None);
        let value = value.map_err(|_| format!("RRULE UNTIL {:?} is not a date", quoted(&u)))?;
        let at = match (value, start) {
            (When::Utc(n), _) => on_carrier(Utc.from_utc_datetime(&n)),
            (When::Date(d), When::Date(_)) => {
                rrule::Tz::UTC.from_utc_datetime(&d.and_time(NaiveTime::MIN))
            }
            (When::Date(d), _) => {
                let n = d.and_hms_opt(23, 59, 59).expect("a valid time");
                match start {
                    When::Zoned(_, z) => ics::local(&z, n).with_timezone(&carrier),
                    _ => rrule::Tz::UTC.from_utc_datetime(&n),
                }
            }
            (v, When::Zoned(_, z)) => ics::local(&z, v.naive()).with_timezone(&carrier),
            (v, _) => rrule::Tz::UTC.from_utc_datetime(&v.naive()),
        };
        if at < dt_start {
            return Ok((Vec::new(), false));
        }
        parsed = parsed.until(at.with_timezone(&rrule::Tz::UTC));
    }
    let validated = parsed.validate(dt_start).map_err(|e| {
        format!(
            "RRULE is not one calendar-review reads ({})",
            quoted(&e.to_string())
        )
    })?;
    // The crate walks every period from DTSTART, so a rule repeating every
    // few seconds from long ago would take minutes to reach the window.
    let step = match validated.get_freq() {
        rrule::Frequency::Secondly => 1,
        rrule::Frequency::Minutely => 60,
        rrule::Frequency::Hourly => 3_600,
        rrule::Frequency::Daily => 86_400,
        rrule::Frequency::Weekly => 7 * 86_400,
        rrule::Frequency::Monthly => 28 * 86_400,
        rrule::Frequency::Yearly => 365 * 86_400,
    } * i64::from(validated.get_interval().max(1));
    let periods = (on_carrier(range.1) - dt_start).num_seconds() / step;
    if periods > MAX_PERIODS {
        return Err(format!(
            "RRULE repeats too often to walk from its start to the window ({periods} periods, \
             at most {MAX_PERIODS})"
        ));
    }
    if periods > *budget {
        return Err(format!(
            "the feed's recurring events together take more than {FEED_PERIODS} periods to \
             walk to the window"
        ));
    }
    *budget -= periods.max(0);
    let result = rrule::RRuleSet::new(dt_start)
        .rrule(validated)
        .after(on_carrier(range.0))
        .before(on_carrier(range.1))
        .all(SERIES_CAP);
    let occurrences = result
        .dates
        .into_iter()
        .map(|d| match start {
            When::Zoned(_, z) => When::Zoned(d.with_timezone(&z).naive_local(), z),
            When::Date(_) => When::Date(d.naive_utc().date()),
            _ => start.with_naive(d.naive_utc()),
        })
        .collect();
    Ok((occurrences, result.limited))
}

/// Every instance of `events` that overlaps `window`, times read in `shown`
/// where the feed gives no zone.
pub fn expand(events: &[Event], window: (DateTime<Utc>, DateTime<Utc>), shown: Tz) -> Expanded<'_> {
    let mut out = Expanded::default();
    let mut budget = FEED_PERIODS;
    // The instances an override replaces, by series.
    let mut overridden: HashMap<String, HashSet<Key>> = HashMap::new();
    for e in events {
        if let (Some(uid), Some(Ok(rid))) = (
            e.text("UID"),
            read_when(e, "RECURRENCE-ID", &mut Vec::new()),
        ) {
            overridden.entry(uid).or_default().insert(key(&rid, shown));
        }
    }

    for e in events {
        let start = match read_when(e, "DTSTART", &mut out.skipped) {
            Some(Ok(s)) => s,
            Some(Err(m)) => {
                out.skipped.push(format!("{m}; the event is left out"));
                continue;
            }
            None => {
                out.skipped
                    .push(format!("{}: no DTSTART; the event is left out", label(e)));
                continue;
            }
        };
        let span = span_of(e, &start, shown, &mut out.skipped);
        let mut push = |start: When, recurrence_id: Option<When>| {
            let end = add(start, span);
            let (start_at, end_at) = (start.instant(shown), end.instant(shown));
            if overlaps(start_at, end_at, window) {
                out.instances.push(Instance {
                    event: e,
                    start,
                    end,
                    start_at,
                    end_at,
                    recurrence_id,
                });
            }
        };

        if let Some(rid) = read_when(e, "RECURRENCE-ID", &mut out.skipped) {
            match rid {
                Ok(rid) => push(start, Some(rid)),
                Err(m) => {
                    out.skipped
                        .push(format!("{m}; the override is read as a one-off event"));
                    push(start, None);
                }
            }
            continue;
        }

        let rules: Vec<&str> = e.all("RRULE").map(|p| p.value.as_str()).collect();
        let rdates: Vec<When> = e
            .all("RDATE")
            .flat_map(ics::whens)
            .filter_map(|(v, _)| v.ok())
            .collect();
        if rules.is_empty() && rdates.is_empty() {
            push(start, None);
            continue;
        }

        // The window, widened by the event's length so an instance that began
        // before it and runs into it is found, and either side by the most a
        // zone's clock differs from UTC.
        let length = add(start, span).instant(shown) - start.instant(shown);
        let range = (
            window.0 - length - Duration::hours(15),
            window.1 + Duration::hours(15),
        );
        // DTSTART is always the first instance, whether or not the rule
        // matches it.
        let mut starts = vec![start];
        for rule in rules {
            match rule_occurrences(rule, start, range, shown, &mut budget) {
                Ok((found, limited)) => {
                    if limited {
                        out.capped.push(format!(
                            "{}: more than {SERIES_CAP} occurrences near the window; the first \
                             {SERIES_CAP} are read",
                            label(e)
                        ));
                    }
                    starts.extend(found);
                }
                Err(m) => out.skipped.push(format!(
                    "{}: {m}; only its first instance is read",
                    label(e)
                )),
            }
        }
        starts.extend(rdates);

        let excluded: HashSet<Key> = e
            .all("EXDATE")
            .flat_map(ics::whens)
            .filter_map(|(v, _)| v.ok())
            .map(|w| key(&w, shown))
            .collect();
        let replaced = e.text("UID").and_then(|uid| overridden.get(&uid));
        let mut seen = HashSet::new();
        for s in starts {
            let k = key(&s, shown);
            let excluded_day = !s.is_date() && excluded.contains(&Key::Day(s.naive().date()));
            if !seen.insert(k)
                || excluded.contains(&k)
                || excluded_day
                || replaced.is_some_and(|r| r.contains(&k))
            {
                continue;
            }
            push(s, Some(s));
        }
    }
    out.instances
        .sort_by_key(|i| (i.start_at, i.end_at, i.uid()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn cal(body: &str) -> Vec<Event> {
        ics::parse(&format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n{}END:VCALENDAR\r\n",
            body.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(|l| format!("{l}\r\n"))
                .collect::<String>()
        ))
        .unwrap()
    }

    fn starts(x: &Expanded) -> Vec<String> {
        x.instances
            .iter()
            .map(|i| i.start_at.to_rfc3339())
            .collect()
    }

    #[test]
    fn a_weekly_series_skips_its_exdates() {
        let events = cal("
            BEGIN:VEVENT
            UID:weekly@test
            DTSTART:20261201T150000Z
            DTEND:20261201T160000Z
            RRULE:FREQ=WEEKLY;COUNT=5
            EXDATE:20261215T150000Z
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-01T00:00:00Z"), utc("2027-01-31T00:00:00Z")),
            Tz::UTC,
        );
        assert_eq!(
            starts(&x),
            [
                "2026-12-01T15:00:00+00:00",
                "2026-12-08T15:00:00+00:00",
                "2026-12-22T15:00:00+00:00",
                "2026-12-29T15:00:00+00:00",
            ]
        );
        assert!(x.instances.iter().all(|i| i.recurrence_id == Some(i.start)));
        assert_eq!(x.instances[0].end_at, utc("2026-12-01T16:00:00Z"));
    }

    #[test]
    fn an_overridden_instance_takes_the_place_of_the_one_it_replaces() {
        let events = cal("
            BEGIN:VEVENT
            UID:standup@test
            DTSTART;TZID=Europe/Paris:20261207T093000
            DURATION:PT15M
            RRULE:FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR;UNTIL=20261211T235959Z
            SUMMARY:Standup
            END:VEVENT
            BEGIN:VEVENT
            UID:standup@test
            RECURRENCE-ID;TZID=Europe/Paris:20261209T093000
            DTSTART;TZID=Europe/Paris:20261209T140000
            DTEND;TZID=Europe/Paris:20261209T143000
            SUMMARY:Standup (moved)
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-07T00:00:00Z"), utc("2026-12-14T00:00:00Z")),
            Tz::UTC,
        );
        assert_eq!(
            starts(&x),
            [
                "2026-12-07T08:30:00+00:00",
                "2026-12-08T08:30:00+00:00",
                "2026-12-09T13:00:00+00:00",
                "2026-12-10T08:30:00+00:00",
                "2026-12-11T08:30:00+00:00",
            ]
        );
        let moved = &x.instances[2];
        assert_eq!(
            moved.event.text("SUMMARY").as_deref(),
            Some("Standup (moved)")
        );
        assert_eq!(moved.end_at, utc("2026-12-09T13:30:00Z"));
        assert_eq!(
            moved.recurrence_id.unwrap().instant(Tz::UTC),
            utc("2026-12-09T08:30:00Z")
        );
    }

    #[test]
    fn a_zoned_series_keeps_its_wall_clock_across_a_dst_change() {
        // America/New_York leaves daylight time on 2026-11-01.
        let events = cal("
            BEGIN:VEVENT
            UID:dst@test
            DTSTART;TZID=America/New_York:20261026T090000
            DTEND;TZID=America/New_York:20261026T100000
            RRULE:FREQ=WEEKLY;COUNT=3
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-10-01T00:00:00Z"), utc("2026-11-30T00:00:00Z")),
            Tz::UTC,
        );
        assert_eq!(
            starts(&x),
            [
                "2026-10-26T13:00:00+00:00",
                "2026-11-02T14:00:00+00:00",
                "2026-11-09T14:00:00+00:00",
            ]
        );
        assert!(
            x.instances
                .iter()
                .all(|i| i.end_at - i.start_at == Duration::hours(1))
        );
    }

    #[test]
    fn all_day_events_cover_their_days_in_the_zone_shown() {
        let events = cal("
            BEGIN:VEVENT
            UID:trip@test
            DTSTART;VALUE=DATE:20261224
            DTEND;VALUE=DATE:20261227
            END:VEVENT
            BEGIN:VEVENT
            UID:birthday@test
            DTSTART;VALUE=DATE:20260105
            RRULE:FREQ=YEARLY
            END:VEVENT
        ");
        let sydney = chrono_tz::Australia::Sydney;
        let x = expand(
            &events,
            (utc("2026-12-20T00:00:00Z"), utc("2027-01-10T00:00:00Z")),
            sydney,
        );
        assert_eq!(x.instances.len(), 2);
        let trip = &x.instances[0];
        assert_eq!(
            trip.start,
            When::Date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap())
        );
        assert_eq!(
            trip.end,
            When::Date(NaiveDate::from_ymd_opt(2026, 12, 27).unwrap())
        );
        assert_eq!(trip.start_at, utc("2026-12-23T13:00:00Z"));
        let birthday = &x.instances[1];
        assert_eq!(
            birthday.start,
            When::Date(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap())
        );
        assert_eq!(birthday.end_at - birthday.start_at, Duration::days(1));
    }

    #[test]
    fn floating_times_are_read_in_the_zone_shown() {
        let events = cal("
            BEGIN:VEVENT
            UID:floating@test
            DTSTART:20261214T090000
            DTEND:20261214T100000
            RRULE:FREQ=DAILY;COUNT=2
            END:VEVENT
        ");
        let window = (utc("2026-12-13T00:00:00Z"), utc("2026-12-17T00:00:00Z"));
        let x = expand(&events, window, chrono_tz::America::Chicago);
        assert_eq!(
            starts(&x),
            ["2026-12-14T15:00:00+00:00", "2026-12-15T15:00:00+00:00"]
        );
        let x = expand(&events, window, chrono_tz::Asia::Tokyo);
        assert_eq!(
            starts(&x),
            ["2026-12-14T00:00:00+00:00", "2026-12-15T00:00:00+00:00"]
        );
        assert!(matches!(x.instances[0].start, When::Floating(_)));
    }

    #[test]
    fn rdates_add_instances_and_an_unbounded_rule_is_read_only_near_the_window() {
        let events = cal("
            BEGIN:VEVENT
            UID:daily@test
            DTSTART:20200101T120000Z
            RRULE:FREQ=DAILY
            RDATE:20261216T180000Z,20300101T000000Z
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-16T00:00:00Z"), utc("2026-12-18T00:00:00Z")),
            Tz::UTC,
        );
        assert_eq!(
            starts(&x),
            [
                "2026-12-16T12:00:00+00:00",
                "2026-12-16T18:00:00+00:00",
                "2026-12-17T12:00:00+00:00",
            ]
        );
        assert!(x.capped.is_empty());
    }

    #[test]
    fn instances_are_clipped_to_the_window() {
        let events = cal("
            BEGIN:VEVENT
            UID:long@test
            DTSTART:20261215T220000Z
            DTEND:20261216T020000Z
            END:VEVENT
            BEGIN:VEVENT
            UID:after@test
            DTSTART:20261217T000000Z
            DTEND:20261217T010000Z
            END:VEVENT
            BEGIN:VEVENT
            UID:before@test
            DTSTART:20261215T200000Z
            DTEND:20261216T000000Z
            END:VEVENT
            BEGIN:VEVENT
            UID:point@test
            DTSTART:20261216T000000Z
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-16T00:00:00Z"), utc("2026-12-17T00:00:00Z")),
            Tz::UTC,
        );
        let uids: Vec<String> = x.instances.iter().map(|i| i.uid().unwrap()).collect();
        assert_eq!(uids, ["long@test", "point@test"]);
    }

    #[test]
    fn what_cannot_be_read_is_said() {
        let events = cal("
            BEGIN:VEVENT
            UID:nostart@test
            SUMMARY:x
            END:VEVENT
            BEGIN:VEVENT
            UID:oddzone@test
            DTSTART;TZID=Somewhere Standard Time:20261216T090000
            END:VEVENT
            BEGIN:VEVENT
            UID:badrule@test
            DTSTART:20261216T090000Z
            RRULE:FREQ=SOMETIMES
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-16T00:00:00Z"), utc("2026-12-17T00:00:00Z")),
            Tz::UTC,
        );
        assert_eq!(x.instances.len(), 2);
        assert_eq!(x.skipped.len(), 3, "{:?}", x.skipped);
        assert!(x.skipped.iter().any(|s| s.contains("nostart@test")));
        assert!(x.skipped.iter().any(|s| s.contains("floating")));
        assert!(x.skipped.iter().any(|s| s.contains("badrule@test")));
    }

    #[test]
    fn a_rule_too_frequent_to_walk_to_the_window_is_read_as_its_first_instance() {
        let events = cal("
            BEGIN:VEVENT
            UID:often@test
            DTSTART:20200101T000000Z
            RRULE:FREQ=SECONDLY
            END:VEVENT
        ");
        let started = std::time::Instant::now();
        let x = expand(
            &events,
            (utc("2026-12-01T00:00:00Z"), utc("2026-12-08T00:00:00Z")),
            Tz::UTC,
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(x.instances.is_empty());
        assert!(x.skipped[0].contains("too often"), "{:?}", x.skipped);
    }

    #[test]
    fn a_rule_repeating_every_minute_is_capped_and_says_so() {
        let events = cal("
            BEGIN:VEVENT
            UID:busy@test
            DTSTART:20261201T000000Z
            RRULE:FREQ=MINUTELY
            END:VEVENT
        ");
        let x = expand(
            &events,
            (utc("2026-12-01T00:00:00Z"), utc("2026-12-08T00:00:00Z")),
            Tz::UTC,
        );
        assert!(x.instances.len() <= SERIES_CAP as usize + 1);
        assert_eq!(x.capped.len(), 1);
    }
}
