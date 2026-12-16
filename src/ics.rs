//! An iCalendar document as calendar-review reads it: its `VEVENT`s, each
//! a list of properties with their parameters and raw values, and the date
//! and duration values those properties hold (RFC 5545 sections 3.3.4, 3.3.5
//! and 3.3.6). Content lines are read by the `icalendar` crate's parser.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

/// One property: its name upper-cased, its parameters (names upper-cased,
/// values unquoted) and its value as written, still escaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prop {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}

impl Prop {
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The value as TEXT, unescaped.
    pub fn text(&self) -> String {
        unescape(&self.value)
    }
}

/// One `VEVENT`, without its nested components (alarms).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Event {
    pub props: Vec<Prop>,
}

impl Event {
    pub fn get(&self, name: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.name == name)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Prop> + 'a {
        self.props.iter().filter(move |p| p.name == name)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name).map(Prop::text).filter(|t| !t.is_empty())
    }
}

/// The events of every `VCALENDAR` in `input`, in document order.
pub fn parse(input: &str) -> Result<Vec<Event>, String> {
    let unfolded = icalendar::parser::unfold(input.trim_start_matches('\u{feff}'));
    let roots = icalendar::parser::read_components(&unfolded)
        .map_err(|_| "the feed is not a valid iCalendar document".to_string())?;
    if !roots
        .iter()
        .any(|r| r.name.as_str().eq_ignore_ascii_case("VCALENDAR"))
    {
        return Err("the feed holds no VCALENDAR".into());
    }
    let mut events = Vec::new();
    for root in &roots {
        if !root.name.as_str().eq_ignore_ascii_case("VCALENDAR") {
            continue;
        }
        for c in &root.components {
            if c.name.as_str().eq_ignore_ascii_case("VEVENT") {
                events.push(Event {
                    props: c.properties.iter().map(prop).collect(),
                });
            }
        }
    }
    Ok(events)
}

fn prop(p: &icalendar::parser::Property) -> Prop {
    Prop {
        name: p.name.as_str().to_ascii_uppercase(),
        params: p
            .params
            .iter()
            .map(|param| {
                let v = param.val.as_ref().map(|v| v.as_str()).unwrap_or_default();
                (
                    param.key.as_str().to_ascii_uppercase(),
                    v.trim_matches('"').to_string(),
                )
            })
            .collect(),
        value: p.val.as_str().to_string(),
    }
}

/// A TEXT value unescaped: `\n` and `\N` are line breaks, `\,` `\;` `\\`
/// themselves.
pub fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// A DATE or DATE-TIME value as written: which of the four forms it takes
/// decides how it is placed in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// A day, with no time of day: an all-day event's.
    Date(NaiveDate),
    /// A wall-clock time in no zone: read in the zone being shown.
    Floating(NaiveDateTime),
    /// A UTC time (`...Z`).
    Utc(NaiveDateTime),
    /// A wall-clock time in an IANA zone (`TZID=`).
    Zoned(NaiveDateTime, Tz),
}

/// `naive` in `zone`. A time a DST change skips is read an hour later, the
/// first moment after the gap that clocks show; a repeated time is its first
/// occurrence.
pub fn local<Z: TimeZone>(zone: &Z, naive: NaiveDateTime) -> DateTime<Utc> {
    zone.from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            zone.from_local_datetime(&(naive + Duration::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

impl When {
    pub fn is_date(&self) -> bool {
        matches!(self, When::Date(_))
    }

    /// The moment this names, reading a date (as its midnight) and a floating
    /// time in `shown`.
    pub fn instant(&self, shown: Tz) -> DateTime<Utc> {
        match *self {
            When::Date(d) => local(&shown, d.and_time(NaiveTime::MIN)),
            When::Floating(n) => local(&shown, n),
            When::Utc(n) => Utc.from_utc_datetime(&n),
            When::Zoned(n, z) => local(&z, n),
        }
    }

    /// The wall-clock reading: a date's midnight, a UTC time's UTC reading.
    pub fn naive(&self) -> NaiveDateTime {
        match *self {
            When::Date(d) => d.and_time(NaiveTime::MIN),
            When::Floating(n) | When::Utc(n) | When::Zoned(n, _) => n,
        }
    }

    /// The same kind of value at another wall-clock reading.
    pub fn with_naive(&self, n: NaiveDateTime) -> When {
        match *self {
            When::Date(_) => When::Date(n.date()),
            When::Floating(_) => When::Floating(n),
            When::Utc(_) => When::Utc(n),
            When::Zoned(_, z) => When::Zoned(n, z),
        }
    }
}

/// What a TZID names, when it is an IANA zone: as written, or the end of a
/// longer name some producers write (`/example.org/2024/Europe/Paris`).
pub fn tzid(raw: &str) -> Option<Tz> {
    let raw = raw.trim().trim_matches('"');
    if let Ok(z) = raw.parse::<Tz>() {
        return Some(z);
    }
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty()).collect();
    (1..parts.len()).find_map(|skip| parts[skip..].join("/").parse::<Tz>().ok())
}

/// What a date value could not be read as, for the caller's `skipped`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateError {
    Invalid(String),
    /// A TZID that is not an IANA name; the time is read as floating.
    UnknownZone(String),
}

fn date(raw: &str) -> Option<NaiveDate> {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDate::from_ymd_opt(
        raw[..4].parse().ok()?,
        raw[4..6].parse().ok()?,
        raw[6..].parse().ok()?,
    )
}

fn time(raw: &str) -> Option<NaiveTime> {
    if raw.len() != 6 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let second: u32 = raw[4..].parse().ok()?;
    // A leap second (60) is read as the last second of its minute.
    NaiveTime::from_hms_opt(
        raw[..2].parse().ok()?,
        raw[2..4].parse().ok()?,
        second.min(59),
    )
}

/// One DATE or DATE-TIME value, `tzid` the property's TZID parameter. A
/// TZID that names no IANA zone gives the time as floating, with the zone in
/// the error beside it.
pub fn when(raw: &str, tzid_param: Option<&str>) -> (Result<When, DateError>, Option<DateError>) {
    let raw = raw.trim();
    let invalid = || (Err(DateError::Invalid(raw.to_string())), None);
    if let Some(d) = date(raw) {
        return (Ok(When::Date(d)), None);
    }
    let Some((d, t)) = raw.split_once(['T', 't']) else {
        return invalid();
    };
    let (t, utc) = match t.strip_suffix(['Z', 'z']) {
        Some(t) => (t, true),
        None => (t, false),
    };
    let (Some(d), Some(t)) = (date(d), time(t)) else {
        return invalid();
    };
    let n = d.and_time(t);
    if utc {
        return (Ok(When::Utc(n)), None);
    }
    match tzid_param {
        None => (Ok(When::Floating(n)), None),
        Some(z) => match tzid(z) {
            Some(Tz::UTC) => (Ok(When::Utc(n)), None),
            Some(z) => (Ok(When::Zoned(n, z)), None),
            None => (
                Ok(When::Floating(n)),
                Some(DateError::UnknownZone(z.to_string())),
            ),
        },
    }
}

/// The values of a property that may hold several, comma-separated
/// (`EXDATE`, `RDATE`). A PERIOD's start is its value.
pub fn whens(p: &Prop) -> Vec<(Result<When, DateError>, Option<DateError>)> {
    p.value
        .split(',')
        .filter(|v| !v.trim().is_empty())
        .map(|v| when(v.split('/').next().unwrap_or(v), p.param("TZID")))
        .collect()
}

/// A DURATION value: nominal days (which follow the wall clock across a DST
/// change) and exact seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Span {
    pub days: i64,
    pub seconds: i64,
}

/// A DURATION value (`P1D`, `PT1H30M`, `-P2W`).
pub fn duration(raw: &str) -> Option<Span> {
    let raw = raw.trim();
    let (sign, rest) = match raw.as_bytes().first()? {
        b'-' => (-1, &raw[1..]),
        b'+' => (1, &raw[1..]),
        _ => (1, raw),
    };
    let rest = rest.strip_prefix(['P', 'p'])?;
    let mut span = Span::default();
    let mut number = String::new();
    let mut in_time = false;
    let mut any = false;
    for c in rest.chars() {
        match c.to_ascii_uppercase() {
            d if d.is_ascii_digit() => number.push(d),
            'T' if number.is_empty() => in_time = true,
            unit => {
                let n: i64 = number.parse().ok()?;
                number.clear();
                any = true;
                match (unit, in_time) {
                    ('W', false) => span.days += n * 7,
                    ('D', false) => span.days += n,
                    ('H', true) => span.seconds += n * 3600,
                    ('M', true) => span.seconds += n * 60,
                    ('S', true) => span.seconds += n,
                    _ => return None,
                }
            }
        }
    }
    if !number.is_empty() || !any {
        return None;
    }
    span.days *= sign;
    span.seconds *= sign;
    Some(span)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_from_folded_lines_with_their_parameters() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Paris\r\n\
                   END:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:a@example.com\r\n\
                   DTSTART;TZID=\"Europe/Paris\":20261214T090000\r\nSUMMARY:Plan\\, then\r\n  \
                   ship\\nnow\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\n\
                   END:VCALENDAR\r\n";
        let events = parse(ics).unwrap();
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(
            e.get("DTSTART").unwrap().param("TZID"),
            Some("Europe/Paris")
        );
        assert_eq!(e.text("SUMMARY").as_deref(), Some("Plan, then ship\nnow"));
        assert!(
            e.get("ACTION").is_none(),
            "alarm properties stay in the alarm"
        );
    }

    #[test]
    fn a_document_that_is_not_icalendar_is_refused() {
        assert!(parse("<html>nope</html>").is_err());
        assert!(parse("BEGIN:VEVENT\r\nUID:x\r\nEND:VEVENT\r\n").is_err());
        assert_eq!(
            parse("BEGIN:VCALENDAR\nVERSION:2.0\nEND:VCALENDAR\n").unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn date_values_take_their_four_forms() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        assert_eq!(when("20261214", None).0, Ok(When::Date(d)));
        let n = d.and_hms_opt(9, 30, 0).unwrap();
        assert_eq!(when("20261214T093000", None).0, Ok(When::Floating(n)));
        assert_eq!(when("20261214T093000Z", None).0, Ok(When::Utc(n)));
        assert_eq!(
            when("20261214T093000", Some("America/New_York")).0,
            Ok(When::Zoned(n, chrono_tz::America::New_York))
        );
        assert_eq!(
            when("20261214T093000", Some("/example.org/2024/Europe/Paris")).0,
            Ok(When::Zoned(n, chrono_tz::Europe::Paris))
        );
        let (v, e) = when("20261214T093000", Some("Pacific Standard Time"));
        assert_eq!(v, Ok(When::Floating(n)));
        assert!(matches!(e, Some(DateError::UnknownZone(_))));
        assert!(when("2026-12-14", None).0.is_err());
    }

    #[test]
    fn durations_are_nominal_days_and_exact_seconds() {
        assert_eq!(
            duration("P1D"),
            Some(Span {
                days: 1,
                seconds: 0
            })
        );
        assert_eq!(
            duration("PT1H30M"),
            Some(Span {
                days: 0,
                seconds: 5400
            })
        );
        assert_eq!(
            duration("-P2W"),
            Some(Span {
                days: -14,
                seconds: 0
            })
        );
        assert_eq!(
            duration("P1DT2H"),
            Some(Span {
                days: 1,
                seconds: 7200
            })
        );
        assert_eq!(duration("P"), None);
        assert_eq!(duration("PT1D"), None);
        assert_eq!(duration("1H"), None);
    }
}
