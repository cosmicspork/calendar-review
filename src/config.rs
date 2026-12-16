//! The feeds calendar-review reads. Under Tracon they are the instance's
//! `<data>/plugin.toml`; standalone, `config.toml` in the config directory
//! (`$XDG_CONFIG_HOME/calendar-review`, or `~/.config/calendar-review`). Both
//! hold the same shape:
//!
//! ```toml
//! # The feed a call reads when it names none.
//! default = "personal"
//! # The zone times are shown in, and floating times and dates are read in,
//! # unless a feed or a call says otherwise. UTC unless given.
//! time_zone = "Europe/Berlin"
//!
//! [feeds.personal]
//! name = "Personal"              # shown by `calendars`; the feed's key unless given
//!
//! [feeds.work]
//! time_zone = "America/Chicago"
//! # Send the requested window as these query parameters (RFC 3339, UTC), for a
//! # feed that answers only the range it is asked for.
//! window_query = { start = "start", end = "end" }
//! ```
//!
//! No secret is kept here: a feed's URL can be all it takes to read the
//! calendar, so the URL and any token are a credential. Under Tracon they come
//! with each call, lent by the node; standalone, the CLI reads them from the
//! environment (see [`source_env`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{Value, json};

/// The credential a call is lent for its feed: `calendar`, or
/// `calendar-<feed>`.
pub const CREDENTIAL: &str = "calendar";

/// The fields of a feed's credential: `URL`, required, and `TOKEN`, sent as
/// `Authorization: Bearer` when set.
pub const SOURCE_FIELDS: [&str; 2] = ["URL", "TOKEN"];

/// The environment variable the standalone CLI reads `field` of `feed`'s
/// source from: `CALENDAR_REVIEW_<FEED>_<FIELD>`, the feed name upper-cased
/// with anything but letters and digits as `_` (so `work-team` is
/// `CALENDAR_REVIEW_WORK_TEAM_URL`).
pub fn source_env(feed: &str, field: &str) -> String {
    let feed: String = feed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("CALENDAR_REVIEW_{feed}_{field}")
}

/// The binding a call naming `feed` is lent, as the node's `select = "feed"`
/// names it: `calendar` when the call names none, `calendar-<feed>`
/// otherwise.
pub fn binding(feed: Option<&str>) -> String {
    match feed {
        None => CREDENTIAL.to_string(),
        Some(f) => format!("{CREDENTIAL}-{f}"),
    }
}

/// A feed name: 1-64 letters, digits, `_`, `-` or `.`, which a Tracon
/// binding name (`calendar-<feed>`) can hold.
pub fn feed_name(raw: &str) -> Result<&str, String> {
    if raw.is_empty()
        || raw.len() > 64
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!(
            "feed {raw:?} must be 1-64 letters, digits, '_', '-' or '.'"
        ));
    }
    Ok(raw)
}

/// An IANA zone name, as `time_zone` and a call's `tz` give it.
pub fn zone(raw: &str) -> Result<Tz, String> {
    raw.parse::<Tz>()
        .map_err(|_| format!("{raw:?} is not an IANA time zone name, such as Europe/Paris"))
}

/// How the requested window is passed to a feed that wants it: the names of
/// the query parameters that carry its start and end.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowQuery {
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Feed {
    /// Shown by `calendars`; the feed's key unless given.
    pub name: Option<String>,
    pub time_zone: Option<Tz>,
    pub window_query: Option<WindowQuery>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFeed {
    name: Option<String>,
    time_zone: Option<String>,
    window_query: Option<WindowQuery>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    default: Option<String>,
    time_zone: Option<String>,
    #[serde(default)]
    feeds: BTreeMap<String, RawFeed>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    /// The feed a call that names none reads.
    pub default: Option<String>,
    /// The zone of a feed that names none; UTC when unset.
    pub time_zone: Option<Tz>,
    pub feeds: BTreeMap<String, Feed>,
}

fn query_param(name: &str, which: &str, raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.len() > 64
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!(
            "feeds.{name}.window_query.{which} {raw:?} must be 1-64 letters, digits, '_', '-' or '.'"
        ));
    }
    Ok(())
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut feeds = BTreeMap::new();
        for (key, raw) in raw.feeds {
            feed_name(&key)?;
            let time_zone = raw
                .time_zone
                .as_deref()
                .map(zone)
                .transpose()
                .map_err(|e| format!("feeds.{key}.time_zone: {e}"))?;
            if let Some(q) = &raw.window_query {
                query_param(&key, "start", &q.start)?;
                query_param(&key, "end", &q.end)?;
                if q.start == q.end {
                    return Err(format!(
                        "feeds.{key}.window_query names {:?} for both start and end",
                        q.start
                    ));
                }
            }
            if let Some(n) = &raw.name
                && (n.trim().is_empty() || n.chars().any(char::is_control))
            {
                return Err(format!("feeds.{key}.name {n:?} is not a display name"));
            }
            feeds.insert(
                key,
                Feed {
                    name: raw.name,
                    time_zone,
                    window_query: raw.window_query,
                },
            );
        }
        if let Some(d) = &raw.default
            && !feeds.contains_key(d)
        {
            return Err(format!("default names feed {d:?}, which is not configured"));
        }
        let time_zone = raw
            .time_zone
            .as_deref()
            .map(zone)
            .transpose()
            .map_err(|e| format!("time_zone: {e}"))?;
        Ok(Self {
            default: raw.default,
            time_zone,
            feeds,
        })
    }

    /// Read `path` when it exists. A missing file configures no feed; an
    /// unreadable or invalid one is an error naming it.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The feed a call reads: the one it names, or the default.
    pub fn feed(&self, named: Option<&str>) -> Result<(&str, &Feed), String> {
        let name = match named.or(self.default.as_deref()) {
            Some(n) => n,
            None => return Err("the call names no feed and no default is configured".into()),
        };
        self.feeds
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
            .ok_or_else(|| format!("feed {name:?} is not configured"))
    }

    /// The zone a feed's times are shown and read in: its own, the
    /// configuration's, or UTC.
    pub fn zone_of(&self, feed: &Feed) -> Tz {
        feed.time_zone.or(self.time_zone).unwrap_or(Tz::UTC)
    }

    /// The feeds as `calendars` lists them: names and options, never a
    /// source, and nothing fetched.
    pub fn describe(&self) -> Vec<Value> {
        self.feeds
            .iter()
            .map(|(key, f)| {
                json!({
                    "feed": key,
                    "name": f.name.as_deref().unwrap_or(key),
                    "time_zone": self.zone_of(f).name(),
                    "default": self.default.as_deref() == Some(key.as_str()),
                    "window_query": f.window_query.is_some(),
                })
            })
            .collect()
    }
}

/// `<data>/plugin.toml`: the one place a node gives a plugin instance its own
/// configuration.
pub fn plugin_file(data: &Path) -> PathBuf {
    data.join("plugin.toml")
}

/// The standalone configuration directory: `$XDG_CONFIG_HOME/calendar-review`,
/// or `~/.config/calendar-review`.
pub fn standalone_dir(get: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(x) = get("XDG_CONFIG_HOME").filter(|x| Path::new(x).is_absolute()) {
        return Ok(Path::new(&x).join("calendar-review"));
    }
    let home = get("HOME")
        .filter(|h| !h.is_empty())
        .ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    Ok(Path::new(&home).join(".config").join("calendar-review"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: &str = r#"
        default = "personal"
        time_zone = "Europe/Berlin"

        [feeds.personal]
        name = "Personal"

        [feeds.team]
        time_zone = "America/Chicago"
        window_query = { start = "from", end = "to" }
    "#;

    #[test]
    fn feeds_parse_with_their_defaults() {
        let c = Config::parse(BOTH).unwrap();
        assert_eq!(c.default.as_deref(), Some("personal"));
        let (name, personal) = c.feed(None).unwrap();
        assert_eq!(name, "personal");
        assert_eq!(c.zone_of(personal), chrono_tz::Europe::Berlin);
        let (_, team) = c.feed(Some("team")).unwrap();
        assert_eq!(c.zone_of(team), chrono_tz::America::Chicago);
        assert_eq!(
            team.window_query,
            Some(WindowQuery {
                start: "from".into(),
                end: "to".into()
            })
        );
        assert!(c.feed(Some("nope")).is_err());
        let listed = c.describe();
        assert_eq!(listed[0]["name"], "Personal");
        assert_eq!(listed[0]["default"], true);
        assert_eq!(listed[1]["name"], "team");
        assert_eq!(listed[1]["window_query"], true);
    }

    #[test]
    fn mistakes_are_refused_by_name() {
        for (bad, says) in [
            ("[feeds.a]\nurl = \"https://x\"", "url"),
            ("[feeds.a]\ntime_zone = \"Mars/Olympus\"", "IANA"),
            ("time_zone = \"CEST\"", "IANA"),
            (
                "[feeds.a]\nwindow_query = { start = \"s\", end = \"s\" }",
                "both",
            ),
            (
                "[feeds.a]\nwindow_query = { start = \"a b\", end = \"e\" }",
                "window_query.start",
            ),
            ("[feeds.\"a b\"]", "letters"),
            ("[feeds.a]\nname = \" \"", "display name"),
            ("default = \"a\"", "not configured"),
        ] {
            let err = Config::parse(bad).unwrap_err();
            assert!(err.contains(says), "{bad}: {err}");
        }
    }

    #[test]
    fn a_missing_file_configures_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(&plugin_file(dir.path())).unwrap();
        assert_eq!(c, Config::default());
        assert!(c.feed(None).is_err());
    }

    #[test]
    fn bindings_follow_the_select_rule() {
        assert_eq!(binding(None), "calendar");
        assert_eq!(binding(Some("work")), "calendar-work");
    }

    #[test]
    fn standalone_sources_are_named_for_their_feed() {
        assert_eq!(
            source_env("work-team", "URL"),
            "CALENDAR_REVIEW_WORK_TEAM_URL"
        );
        assert_eq!(
            source_env("personal", "TOKEN"),
            "CALENDAR_REVIEW_PERSONAL_TOKEN"
        );
    }

    #[test]
    fn the_standalone_directory_follows_xdg() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            standalone_dir(env(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")])).unwrap(),
            Path::new("/x/calendar-review")
        );
        assert_eq!(
            standalone_dir(env(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/h")])).unwrap(),
            Path::new("/h/.config/calendar-review")
        );
        assert!(standalone_dir(env(&[])).is_err());
    }
}
