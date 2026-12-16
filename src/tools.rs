//! What the three tools answer, the same under `serve` and from the CLI:
//! their arguments read and checked, the feed fetched and its events placed
//! in the window asked for.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, Utc};
use chrono_tz::Tz;
use serde_json::{Map, Value, json};

use crate::config::{self, Config};
use crate::expand::{self, Instance};
use crate::fetch::{Fetcher, Source};
use crate::ics::{self, When};

pub const TOOLS: [&str; 3] = ["calendars", "events", "freebusy"];

/// A window is cut to this many days.
pub const MAX_WINDOW_DAYS: i64 = 62;
/// The window when a call gives no end.
pub const DEFAULT_WINDOW_DAYS: i64 = 7;
pub const DEFAULT_LIMIT: u64 = 100;
pub const MAX_LIMIT: u64 = 500;
/// The most busy intervals `freebusy` returns.
pub const MAX_BUSY: usize = 1000;
/// A description is cut at this many characters, a summary or location at
/// [`TEXT_CAP`].
pub const DESCRIPTION_CAP: usize = 2000;
pub const TEXT_CAP: usize = 500;

/// The feed a call names, and its arguments without `feed`.
///
/// The manifest's `select = "feed"` has the node lend only the binding this
/// names, so the two must read `feed` alike: absent, `null` or `""` is the
/// default (`calendar`), any other string `calendar-<feed>`, untrimmed.
pub fn take_feed(args: &Value) -> Result<(Option<String>, Value), String> {
    let mut args = match args {
        Value::Null => Value::Object(Map::new()),
        Value::Object(_) => args.clone(),
        _ => return Err("the arguments must be an object".into()),
    };
    let feed = match args.as_object_mut().and_then(|o| o.remove("feed")) {
        None | Some(Value::Null) => None,
        Some(Value::String(f)) if f.is_empty() => None,
        Some(Value::String(f)) => Some(config::feed_name(&f)?.to_string()),
        Some(_) => return Err("feed expects a string".into()),
    };
    Ok((feed, args))
}

fn allowed(tool: &str, args: &Value, names: &[&str]) -> Result<(), String> {
    let Some(o) = args.as_object() else {
        return Ok(());
    };
    for k in o.keys() {
        if !names.contains(&k.as_str()) {
            let takes = if names.is_empty() {
                "takes no other argument".to_string()
            } else {
                format!("takes feed, {}", names.join(", "))
            };
            return Err(format!("{tool} {takes}; not {k}"));
        }
    }
    Ok(())
}

fn string<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        Some(_) => Err(format!("{name} expects a string")),
    }
}

/// The zone a call is answered in: its `tz`, else the feed's.
pub fn zone(args: &Value, feed_zone: Tz) -> Result<Tz, String> {
    match string(args, "tz")? {
        Some(z) => config::zone(z).map_err(|e| format!("tz: {e}")),
        None => Ok(feed_zone),
    }
}

/// A moment as a call gives one: RFC 3339, a date (its midnight in `tz`),
/// or a date and time without an offset (in `tz`).
pub fn moment(name: &str, raw: &str, tz: Tz) -> Result<DateTime<Utc>, String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(raw) {
        return Ok(t.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(ics::local(&tz, d.and_time(NaiveTime::MIN)));
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(raw, format) {
            return Ok(ics::local(&tz, n));
        }
    }
    Err(format!(
        "{name} {raw:?} is not a date (YYYY-MM-DD) or a time (RFC 3339, or YYYY-MM-DDTHH:MM in tz)"
    ))
}

/// The window a call asks for, and what was cut from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub capped: Option<String>,
}

/// `days` on from `at`, on the wall clock in `tz`.
fn days_on(at: DateTime<Utc>, days: i64, tz: Tz) -> DateTime<Utc> {
    ics::local(
        &tz,
        at.with_timezone(&tz).naive_local() + Duration::days(days),
    )
}

/// `start` (the start of today in `tz` unless given) to `end` (a week on
/// unless given), cut to [`MAX_WINDOW_DAYS`].
pub fn window(args: &Value, tz: Tz, now: DateTime<Utc>) -> Result<Window, String> {
    let start = match string(args, "start")? {
        Some(s) => moment("start", s, tz)?,
        None => ics::local(
            &tz,
            now.with_timezone(&tz).date_naive().and_time(NaiveTime::MIN),
        ),
    };
    let end = match string(args, "end")? {
        Some(e) => moment("end", e, tz)?,
        None => days_on(start, DEFAULT_WINDOW_DAYS, tz),
    };
    if end <= start {
        return Err("end must be after start".into());
    }
    let longest = days_on(start, MAX_WINDOW_DAYS, tz);
    if end > longest {
        return Ok(Window {
            start,
            end: longest,
            capped: Some(format!(
                "window: at most {MAX_WINDOW_DAYS} days are read at once; this answer ends at {}, \
                 so ask again from there for the rest",
                shown(longest, tz)
            )),
        });
    }
    Ok(Window {
        start,
        end,
        capped: None,
    })
}

fn limit(args: &Value) -> Result<u64, String> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(DEFAULT_LIMIT),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_LIMIT).contains(&n) => Ok(n),
            _ => Err(format!(
                "limit expects a whole number from 1 to {MAX_LIMIT}"
            )),
        },
    }
}

fn shown(t: DateTime<Utc>, tz: Tz) -> String {
    t.with_timezone(&tz)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn when_shown(w: &When, tz: Tz) -> String {
    match w {
        When::Date(d) => d.format("%Y-%m-%d").to_string(),
        _ => shown(w.instant(tz), tz),
    }
}

/// `text` cut at `cap` characters; true when cut.
fn capped(text: String, cap: usize) -> (String, bool) {
    match text.char_indices().nth(cap) {
        Some((i, _)) => (text[..i].to_string(), true),
        None => (text, false),
    }
}

fn person(p: &ics::Prop) -> Value {
    let v = p.value.trim();
    let email = match v.get(..7) {
        Some(m) if m.eq_ignore_ascii_case("mailto:") => &v[7..],
        _ => v,
    };
    json!({
        "name": p.param("CN").map(ics::unescape).filter(|n| !n.is_empty()),
        "email": (!email.is_empty()).then_some(email),
    })
}

/// One instance as `events` returns it.
fn event(i: &Instance, tz: Tz) -> Value {
    let e = i.event;
    let mut truncated = Vec::new();
    let mut text = |name: &str, field: &'static str, cap: usize| {
        e.text(name).map(|t| {
            let (t, cut) = capped(t, cap);
            if cut {
                truncated.push(field);
            }
            t
        })
    };
    let summary = text("SUMMARY", "summary", TEXT_CAP);
    let location = text("LOCATION", "location", TEXT_CAP);
    let description = text("DESCRIPTION", "description", DESCRIPTION_CAP);
    let all_day = i.start.is_date();
    let lower = |name: &str| {
        e.get(name)
            .map(|p| p.value.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
    };
    json!({
        "uid": i.uid(),
        "summary": summary,
        "start": when_shown(&i.start, tz),
        "end": when_shown(&i.end, tz),
        "all_day": all_day,
        "floating": matches!(i.start, When::Floating(_)),
        "event_time_zone": match i.start {
            When::Zoned(_, z) => Some(z.name()),
            When::Utc(_) => Some("UTC"),
            _ => None,
        },
        "location": location,
        "description": description,
        "truncated": truncated,
        "recurring": i.recurrence_id.is_some(),
        "recurrence_id": i.recurrence_id.map(|r| when_shown(&r, tz)),
        "status": lower("STATUS"),
        "transparency": lower("TRANSP").unwrap_or_else(|| "opaque".into()),
        "organizer": e.get("ORGANIZER").map(person),
        "attendees": e.all("ATTENDEE").count(),
    })
}

/// The busy time of `instances` within `window`: each instance that takes
/// its time, clipped to the window, overlapping and touching ones merged.
pub fn busy(
    instances: &[Instance],
    window: (DateTime<Utc>, DateTime<Utc>),
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = instances
        .iter()
        .filter(|i| !i.frees_its_time() && i.end_at > i.start_at)
        .map(|i| (i.start_at.max(window.0), i.end_at.min(window.1)))
        .filter(|(s, e)| e > s)
        .collect();
    spans.sort();
    let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for (s, e) in spans {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// `calendars`: the configured feeds, nothing fetched.
pub fn calendars(c: &Config) -> Value {
    json!({
        "default": c.default,
        "time_zone": c.time_zone.unwrap_or(Tz::UTC).name(),
        "feeds": c.describe(),
    })
}

/// A call to `events` or `freebusy` on one feed.
pub struct Call<'a> {
    pub tool: &'a str,
    pub config: &'a Config,
    pub feed: Option<&'a str>,
    pub args: &'a Value,
    pub now: DateTime<Utc>,
}

/// `events` or `freebusy`, the feed's source given by `source` once the
/// arguments are found good.
pub async fn read(
    call: Call<'_>,
    fetcher: &Fetcher,
    source: impl FnOnce(&str) -> Result<Source, String>,
) -> Result<Value, String> {
    let names: &[&str] = match call.tool {
        "events" => &["start", "end", "tz", "limit"],
        "freebusy" => &["start", "end", "tz"],
        other => return Err(format!("no tool named {other}")),
    };
    allowed(call.tool, call.args, names)?;
    let (name, feed) = call.config.feed(call.feed)?;
    let tz = zone(call.args, call.config.zone_of(feed))?;
    let w = window(call.args, tz, call.now)?;
    let limit = if call.tool == "events" {
        limit(call.args)?
    } else {
        0
    };
    let source = source(name)?;
    let fetched = fetcher
        .fetch(name, &source, feed.window_query.as_ref(), (w.start, w.end))
        .await?;
    let events = ics::parse(&fetched.body).map_err(|e| format!("feed {name}: {e}"))?;
    let expanded = expand::expand(&events, (w.start, w.end), tz);

    let mut capped_notes: Vec<String> = w.capped.into_iter().collect();
    capped_notes.extend(expanded.capped);
    let mut answer = json!({
        "feed": name,
        "name": feed.name.as_deref().unwrap_or(name),
        "time_zone": tz.name(),
        "window": { "start": shown(w.start, tz), "end": shown(w.end, tz) },
    });
    if call.tool == "events" {
        let total = expanded.instances.len();
        let listed: Vec<Value> = expanded
            .instances
            .iter()
            .take(limit as usize)
            .map(|i| event(i, tz))
            .collect();
        if total > listed.len() {
            capped_notes.push(format!(
                "events: {total} in the window, the first {} returned; narrow the window or \
                 raise limit (at most {MAX_LIMIT})",
                listed.len()
            ));
        }
        answer["total"] = json!(total);
        answer["events"] = json!(listed);
    } else {
        let all = busy(&expanded.instances, (w.start, w.end));
        if all.len() > MAX_BUSY {
            capped_notes.push(format!(
                "busy: {} intervals, the first {MAX_BUSY} returned; narrow the window",
                all.len()
            ));
        }
        answer["busy"] = json!(
            all.iter()
                .take(MAX_BUSY)
                .map(|(s, e)| json!({ "start": shown(*s, tz), "end": shown(*e, tz) }))
                .collect::<Vec<_>>()
        );
    }
    answer["capped"] = json!(capped_notes);
    answer["skipped"] = json!(expanded.skipped);
    answer["cached"] = json!(fetched.cached);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn feed_is_read_as_the_node_selects_by_it() {
        let (f, rest) = take_feed(&json!({ "feed": "work", "limit": 5 })).unwrap();
        assert_eq!(f.as_deref(), Some("work"));
        assert_eq!(rest, json!({ "limit": 5 }));
        for none in [
            json!({}),
            json!({ "feed": null }),
            json!({ "feed": "" }),
            Value::Null,
        ] {
            assert_eq!(take_feed(&none).unwrap().0, None, "{none}");
        }
        assert!(take_feed(&json!({ "feed": 1 })).is_err());
        assert!(take_feed(&json!({ "feed": "a b" })).is_err());
    }

    #[test]
    fn the_window_defaults_to_a_week_from_today_and_is_cut_at_its_cap() {
        let berlin = chrono_tz::Europe::Berlin;
        let now = utc("2026-12-16T10:00:00Z");
        let w = window(&json!({}), berlin, now).unwrap();
        assert_eq!(w.start, utc("2026-12-15T23:00:00Z"));
        assert_eq!(w.end, utc("2026-12-22T23:00:00Z"));
        assert_eq!(w.capped, None);

        let w = window(
            &json!({ "start": "2026-12-01", "end": "2027-06-01" }),
            berlin,
            now,
        )
        .unwrap();
        assert_eq!(w.start, utc("2026-11-30T23:00:00Z"));
        assert_eq!(w.end, utc("2027-01-31T23:00:00Z"));
        assert!(w.capped.unwrap().contains("62 days"));

        let w = window(
            &json!({ "start": "2026-12-16T09:00:00-06:00", "end": "2026-12-16T18:00" }),
            berlin,
            now,
        )
        .unwrap();
        assert_eq!(w.start, utc("2026-12-16T15:00:00Z"));
        assert_eq!(w.end, utc("2026-12-16T17:00:00Z"));

        assert!(
            window(
                &json!({ "start": "2026-12-16", "end": "2026-12-16" }),
                berlin,
                now
            )
            .is_err()
        );
        assert!(window(&json!({ "start": "next tuesday" }), berlin, now).is_err());
    }

    #[test]
    fn busy_time_merges_and_skips_free_time() {
        let events = ics::parse(
            "BEGIN:VCALENDAR\r\n\
             BEGIN:VEVENT\r\nUID:a\r\nDTSTART:20261216T090000Z\r\nDTEND:20261216T100000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:b\r\nDTSTART:20261216T093000Z\r\nDTEND:20261216T110000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:c\r\nDTSTART:20261216T110000Z\r\nDTEND:20261216T113000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:d\r\nDTSTART:20261216T130000Z\r\nDTEND:20261216T140000Z\r\nTRANSP:TRANSPARENT\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:e\r\nDTSTART:20261216T150000Z\r\nDTEND:20261216T160000Z\r\nSTATUS:CANCELLED\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:f\r\nDTSTART:20261216T170000Z\r\nDTEND:20261217T020000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:g\r\nDTSTART:20261216T120000Z\r\nEND:VEVENT\r\n\
             END:VCALENDAR\r\n",
        )
        .unwrap();
        let window = (utc("2026-12-16T00:00:00Z"), utc("2026-12-17T00:00:00Z"));
        let x = expand::expand(&events, window, Tz::UTC);
        let b = busy(&x.instances, window);
        assert_eq!(
            b,
            [
                (utc("2026-12-16T09:00:00Z"), utc("2026-12-16T11:30:00Z")),
                (utc("2026-12-16T17:00:00Z"), utc("2026-12-17T00:00:00Z")),
            ]
        );
    }

    #[test]
    fn an_event_is_shown_in_the_zone_asked_for_with_its_text_capped() {
        let long = "x".repeat(DESCRIPTION_CAP + 10);
        let events = ics::parse(&format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a@test\r\n\
             DTSTART;TZID=America/New_York:20261216T090000\r\nDURATION:PT1H\r\n\
             SUMMARY:Review\\, then lunch\r\nDESCRIPTION:{long}\r\nSTATUS:TENTATIVE\r\n\
             ORGANIZER;CN=\"Ada Lovelace\":mailto:ada@example.com\r\n\
             ATTENDEE:mailto:a@example.com\r\nATTENDEE:mailto:b@example.com\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n"
        ))
        .unwrap();
        let window = (utc("2026-12-16T00:00:00Z"), utc("2026-12-17T00:00:00Z"));
        let x = expand::expand(&events, window, Tz::UTC);
        let v = event(&x.instances[0], chrono_tz::Europe::London);
        assert_eq!(v["start"], "2026-12-16T14:00:00Z");
        assert_eq!(v["end"], "2026-12-16T15:00:00Z");
        assert_eq!(v["event_time_zone"], "America/New_York");
        assert_eq!(v["summary"], "Review, then lunch");
        assert_eq!(v["description"].as_str().unwrap().len(), DESCRIPTION_CAP);
        assert_eq!(v["truncated"], json!(["description"]));
        assert_eq!(v["status"], "tentative");
        assert_eq!(v["transparency"], "opaque");
        assert_eq!(
            v["organizer"],
            json!({ "name": "Ada Lovelace", "email": "ada@example.com" })
        );
        assert_eq!(v["attendees"], 2);
        assert_eq!(v["recurring"], false);
    }

    #[test]
    fn unknown_arguments_are_refused_by_name() {
        let e = allowed("freebusy", &json!({ "limit": 3 }), &["start", "end", "tz"]).unwrap_err();
        assert!(e.contains("not limit"), "{e}");
    }
}
