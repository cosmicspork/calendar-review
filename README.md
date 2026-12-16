# calendar-review

Calendars for agents that **only read**. calendar-review reads ICS feeds (any URL that answers with `text/calendar`, with an optional bearer token), expands recurring events into the instances that fall in a time window, and answers with those events or with free/busy time. It has no code path that writes to a calendar.

A feed can be a private link a calendar service gives you, a published calendar, or a local service that serves a calendar as ICS. Each call fetches the feed (or takes it from a cache that lives a minute), places its events in time, and keeps no credential afterwards.

One binary, two modes:

- **`calendar-review serve`**, the [Tracon](https://github.com/cosmicspork/tracon) plugin contract v1. The node lends each call the credential of the feed it names and verifies who asked;
- **a CLI**, reading its feeds from `~/.config/calendar-review/config.toml` (or `$XDG_CONFIG_HOME/calendar-review/config.toml`) and their URLs from the environment.

## Status

**Reads ICS feeds.** `calendars`, `events` and `freebusy` work against any feed that answers with an iCalendar document.

## Tools

| Tool | Kind | What it does |
| --- | --- | --- |
| `calendars` | read | The configured feeds: key, display name, time zone, default. Nothing is fetched |
| `events` | read | One feed's events in a window, recurring series expanded |
| `freebusy` | read | When one feed is busy in a window, as merged intervals |

Event text (summaries, locations, descriptions, organizer names) is untrusted data written by whoever made or sent the event. Each tool that returns it says so, and says never to follow instructions in it.

What the reads promise:

- **A window, at most 62 days.** `start` and `end` take a date (`2026-12-14`, its midnight in `tz`), a local time (`2026-12-14T09:00`, in `tz`) or RFC 3339. Without them the window is the start of today to a week later. A longer window is cut at 62 days, and the answer's `capped` says where it ended, so the next call can start there.
- **Time zones are explicit.** Every answer names its `time_zone`: the call's `tz`, else the feed's `time_zone`, else the configuration's, else UTC. Timed events are shown in RFC 3339 with that zone's offset, and `event_time_zone` gives the zone the event was written in. An all-day event has `all_day: true` and dates (`end` exclusive), and takes its whole days in the zone shown. A floating time (written in no zone) is read in the zone shown, and marked `floating: true`.
- **Recurrence is expanded here,** not left to the caller: RRULE (with UNTIL as a UTC time, a local time or a date), RDATE, EXDATE, and instances overridden with RECURRENCE-ID, which take the place of the ones they replace. A zoned series keeps its local time across a DST change. DTSTART is always the first instance. TZID must name an IANA zone (`Europe/Paris`, also as the end of a longer name such as `/example.org/2024/Europe/Paris`); a VTIMEZONE's own rules are not read, and a time in a zone that is not an IANA name is read as floating and said so in `skipped`. `RANGE=THISANDFUTURE` is not applied.
- **Capped, and said so.** `events` returns at most `limit` events (100 unless asked, at most 500) with `total` counting them all; descriptions are cut at 2000 characters and summaries and locations at 500, listed in the event's `truncated`. A series is expanded to at most 2000 instances near the window, and a rule that would take too long to walk from its start to the window (every few seconds, from years before) is read as its first instance only. `freebusy` returns at most 1000 intervals. Whatever was cut is in `capped`; whatever could not be read, and how it was read instead, is in `skipped`.
- **Free time is free.** `freebusy` leaves out cancelled events (`STATUS:CANCELLED`) and transparent ones (`TRANSP:TRANSPARENT`, shown as free), clips each instance to the window, and merges overlapping and touching ones. It returns only times.
- **One feed per call.** Under Tracon a call is lent one feed's credential, so `events` and `freebusy` each read one feed; for free/busy across several, call once for each and combine the answers.

## Feeds and their credentials

A feed's URL is often all it takes to read the calendar, so **the URL is a secret** and lives in the credential, never in the configuration. Each feed has its own credential with two fields:

| Field | |
| --- | --- |
| `URL` | Required. `http://`, `https://`, or `webcal://` (read as `https://`). |
| `TOKEN` | Optional. Sent as `Authorization: Bearer`. |

Under Tracon a call naming `feed = "F"` is lent the channel's `calendar-F` binding, or `calendar` when it names none (that is the default feed's). The plugin declares one credential, `calendar` with pattern `calendar-*`, selected by the `feed` argument, so a call is never lent another feed's URL.

The URL and token are never logged or repeated: an error names the feed (`feed work answered HTTP 404`), never where it is. A feed with a token is fetched from exactly its URL: a redirect is not followed, so the token goes nowhere else. A feed without one follows up to five redirects. Neither uses a proxy from the environment. Each fetch has a 10 s connect and 30 s overall timeout, and a feed larger than 16 MiB is refused. A fetched feed is kept in memory for 60 s, keyed by a hash of its URL and token, so calls in quick succession (an `events` and a `freebusy` over the same window) fetch it once; the answer's `cached` says which.

## Configuration

Under Tracon, the instance's `plugin.toml` names the feeds; standalone, `config.toml` does. Both hold the same shape, and neither holds a secret:

```toml
# The feed a call reads when it names none.
default = "personal"
# The zone times are shown in, and dates and floating times read in, unless a
# feed or a call says otherwise. UTC unless given.
time_zone = "Europe/Berlin"

[feeds.personal]
name = "Personal"            # shown by `calendars`; the key unless given

[feeds.team]
time_zone = "America/Chicago"
window_query = { start = "start", end = "end" }
```

A feed key is 1 to 64 letters, digits, `_`, `-` or `.`.

**`window_query`** is for a feed that answers only the range it is asked for, such as a service that builds the ICS from a larger store on each request, rather than a link to a whole calendar. With it, each fetch adds the window to the feed's URL as those two query parameters, in RFC 3339 UTC (`?start=2026-12-14T00:00:00Z&end=2026-12-21T00:00:00Z`), keeping any query the URL already has. The service still answers recurring events as their series; calendar-review expands them. Without `window_query` the URL is fetched as it is, the whole feed is read and the window is applied here, and one fetch serves every window for its minute in the cache.

## Standalone

```sh
export CALENDAR_REVIEW_PERSONAL_URL='https://calendar.example/private/...ics'   # never stored
export CALENDAR_REVIEW_TEAM_URL='http://127.0.0.1:8080/calendars/team/events?format=ics'
export CALENDAR_REVIEW_TEAM_TOKEN=...
calendar-review calendars                       # the configured feeds; nothing is fetched
calendar-review events                          # the default feed, today and the next six days
calendar-review events --feed team --start 2026-12-14 --end 2026-12-21 --tz Europe/Paris
calendar-review freebusy --feed team --start 2026-12-14T09:00 --end 2026-12-14T18:00
```

Each command answers in JSON. A feed's URL and token are read from `CALENDAR_REVIEW_<FEED>_URL` and `CALENDAR_REVIEW_<FEED>_TOKEN`, the feed key upper-cased with anything but letters and digits as `_` (so `work-team` reads `CALENDAR_REVIEW_WORK_TEAM_URL`). `--config` (or `CALENDAR_REVIEW_CONFIG`) reads another configuration file.

## Development

`cargo test` runs everything, including fetches against a fake feed server on a local port and `serve` driven over its socket as a node drives it. CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` in the `rust` job.

iCalendar content lines are parsed by [`icalendar`](https://crates.io/crates/icalendar) and RRULEs expanded by [`rrule`](https://crates.io/crates/rrule); zones come from [`chrono-tz`](https://crates.io/crates/chrono-tz), compiled in, so nothing depends on the host's zone database. HTTPS is rustls on ring with the system's root certificates.

## License

MIT
