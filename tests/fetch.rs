//! Fetching against a fake feed server on a local port: the bearer token is
//! sent, the URL and token never appear in an error, the body is capped, and
//! a second read within the minute comes from the cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use calendar_review::config::{Config, WindowQuery};
use calendar_review::fetch::{Fetcher, MAX_BODY, Source};
use calendar_review::tools;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

const TOKEN: &str = "feed-token-0123456789abcdef";
const SECRET_PATH: &str = "/private/s3cr3t-feed-path/basic.ics";

const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n\
BEGIN:VEVENT\r\nUID:standup@test\r\nDTSTART;TZID=Europe/Paris:20261214T093000\r\n\
DURATION:PT15M\r\nRRULE:FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR\r\nSUMMARY:Standup\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:lunch@test\r\nDTSTART:20261215T113000Z\r\nDTEND:20261215T123000Z\r\n\
SUMMARY:Lunch\r\nTRANSP:TRANSPARENT\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";

/// A request as the fake saw it: its path, Authorization and query.
type Hit = (String, Option<String>, HashMap<String, String>);

#[derive(Default)]
struct Fake {
    hits: Mutex<Vec<Hit>>,
}

impl Fake {
    fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.0 == path)
            .count()
    }
}

fn seen(fake: &Fake, path: &str, headers: &HeaderMap, q: HashMap<String, String>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    fake.hits.lock().unwrap().push((path.to_string(), auth, q));
}

fn calendar(body: &'static str) -> Response {
    (
        [(header::CONTENT_TYPE, "text/calendar; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn start() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let app = Router::new()
        .route(
            SECRET_PATH,
            get(
                |State(f): State<Arc<Fake>>,
                 h: HeaderMap,
                 Query(q): Query<HashMap<String, String>>| async move {
                    seen(&f, SECRET_PATH, &h, q);
                    let want = format!("Bearer {TOKEN}");
                    if h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(&want) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            format!("no access to {SECRET_PATH}"),
                        )
                            .into_response();
                    }
                    calendar(ICS)
                },
            ),
        )
        .route(
            "/open/s3cr3t.ics",
            get(|State(f): State<Arc<Fake>>, h: HeaderMap| async move {
                seen(&f, "/open/s3cr3t.ics", &h, HashMap::new());
                calendar(ICS)
            }),
        )
        .route(
            "/moved/s3cr3t.ics",
            get(|| async { Redirect::temporary("/open/s3cr3t.ics") }),
        )
        .route(
            "/big/s3cr3t.ics",
            get(|| async {
                let mut body = String::from("BEGIN:VCALENDAR\r\n");
                body.push_str(&"X".repeat(MAX_BODY + 1));
                ([(header::CONTENT_TYPE, "text/calendar")], body)
            }),
        )
        .route(
            "/page/s3cr3t.ics",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html>sign in to see /page/s3cr3t.ics</html>",
                )
            }),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, fake)
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn window() -> (DateTime<Utc>, DateTime<Utc>) {
    (at("2026-12-14T00:00:00Z"), at("2026-12-21T00:00:00Z"))
}

fn source(base: &str, path: &str, token: Option<&str>) -> Source {
    Source {
        url: format!("{base}{path}"),
        token: token.map(str::to_string),
    }
}

/// An error must name the feed and say nothing of where it is.
fn clean(e: &str) {
    assert!(e.contains("feed home"), "{e}");
    for secret in ["s3cr3t", TOKEN, "127.0.0.1"] {
        assert!(!e.contains(secret), "{e} holds {secret}");
    }
}

#[tokio::test]
async fn the_bearer_token_is_sent_and_a_second_read_comes_from_the_cache() {
    let (base, fake) = start().await;
    let f = Fetcher::new().unwrap();
    let s = source(&base, SECRET_PATH, Some(TOKEN));
    let first = f.fetch("home", &s, None, window()).await.unwrap();
    assert!(!first.cached);
    assert!(first.body.contains("UID:standup@test"));
    let again = f
        .fetch("home", &s, None, (window().0, at("2026-12-15T00:00:00Z")))
        .await
        .unwrap();
    assert!(again.cached, "the same URL within the minute");
    assert_eq!(fake.hits(SECRET_PATH), 1);
    let hits = fake.hits.lock().unwrap().clone();
    assert_eq!(hits[0].1.as_deref(), Some(&*format!("Bearer {TOKEN}")));

    // Another token is another credential: never answered from the cache.
    let other = source(&base, SECRET_PATH, Some("another-token"));
    let e = f.fetch("home", &other, None, window()).await.unwrap_err();
    clean(&e);
    assert!(e.contains("401"), "{e}");
    assert_eq!(fake.hits(SECRET_PATH), 2);
}

#[tokio::test]
async fn the_window_goes_in_the_query_the_feed_names() {
    let (base, fake) = start().await;
    let f = Fetcher::new().unwrap();
    let q = WindowQuery {
        start: "start".into(),
        end: "end".into(),
    };
    let s = source(&base, SECRET_PATH, Some(TOKEN));
    f.fetch("home", &s, Some(&q), window()).await.unwrap();
    f.fetch(
        "home",
        &s,
        Some(&q),
        (window().0, at("2026-12-28T00:00:00Z")),
    )
    .await
    .unwrap();
    let hits = fake.hits.lock().unwrap().clone();
    assert_eq!(hits.len(), 2, "another window is another fetch");
    assert_eq!(hits[0].2["start"], "2026-12-14T00:00:00Z");
    assert_eq!(hits[0].2["end"], "2026-12-21T00:00:00Z");
    assert_eq!(hits[1].2["end"], "2026-12-28T00:00:00Z");
}

#[tokio::test]
async fn failures_name_the_feed_and_never_its_url_or_token() {
    let (base, _) = start().await;
    let f = Fetcher::new().unwrap();
    let w = window();

    let e = f
        .fetch("home", &source(&base, SECRET_PATH, None), None, w)
        .await
        .unwrap_err();
    clean(&e);
    assert!(e.contains("refused"), "{e}");

    let e = f
        .fetch(
            "home",
            &source(&base, "/gone/s3cr3t.ics", Some(TOKEN)),
            None,
            w,
        )
        .await
        .unwrap_err();
    clean(&e);
    assert!(e.contains("404"), "{e}");

    let e = f
        .fetch("home", &source(&base, "/big/s3cr3t.ics", None), None, w)
        .await
        .unwrap_err();
    clean(&e);
    assert!(e.contains("more than 16 MiB"), "{e}");

    let e = f
        .fetch("home", &source(&base, "/page/s3cr3t.ics", None), None, w)
        .await
        .unwrap_err();
    clean(&e);
    assert!(
        e.contains("did not answer with a calendar (content type text/html)"),
        "{e}"
    );

    let e = f
        .fetch(
            "home",
            &source("http://127.0.0.1:9", "/s3cr3t.ics", Some(TOKEN)),
            None,
            w,
        )
        .await
        .unwrap_err();
    clean(&e);
    assert!(e.contains("could not be reached"), "{e}");
}

#[tokio::test]
async fn a_redirect_is_followed_only_without_a_token() {
    let (base, fake) = start().await;
    let f = Fetcher::new().unwrap();
    let got = f
        .fetch(
            "home",
            &source(&base, "/moved/s3cr3t.ics", None),
            None,
            window(),
        )
        .await
        .unwrap();
    assert!(got.body.contains("BEGIN:VEVENT"));
    assert_eq!(fake.hits("/open/s3cr3t.ics"), 1);

    let e = f
        .fetch(
            "home",
            &source(&base, "/moved/s3cr3t.ics", Some(TOKEN)),
            None,
            window(),
        )
        .await
        .unwrap_err();
    clean(&e);
    assert!(e.contains("redirect"), "{e}");
    assert_eq!(
        fake.hits("/open/s3cr3t.ics"),
        1,
        "the token went nowhere else"
    );
}

#[tokio::test]
async fn events_and_freebusy_answer_from_the_feed() {
    let (base, _) = start().await;
    let f = Fetcher::new().unwrap();
    let c = Config::parse(
        "default = \"home\"\n[feeds.home]\nname = \"Home\"\ntime_zone = \"Europe/Paris\"\n",
    )
    .unwrap();
    let args = json!({ "start": "2026-12-14", "end": "2026-12-16" });
    let call = |tool| tools::Call {
        tool,
        config: &c,
        feed: None,
        args: &args,
        now: at("2026-12-14T08:00:00Z"),
    };
    let src = |_: &str| Ok(source(&base, SECRET_PATH, Some(TOKEN)));

    let v = tools::read(call("events"), &f, src).await.unwrap();
    assert_eq!(v["feed"], "home");
    assert_eq!(v["name"], "Home");
    assert_eq!(v["time_zone"], "Europe/Paris");
    assert_eq!(v["window"]["start"], "2026-12-14T00:00:00+01:00");
    assert_eq!(v["total"], 3);
    let summaries: Vec<&Value> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["summary"])
        .collect();
    assert_eq!(summaries, ["Standup", "Standup", "Lunch"]);
    assert_eq!(v["events"][0]["start"], "2026-12-14T09:30:00+01:00");
    assert_eq!(v["events"][0]["end"], "2026-12-14T09:45:00+01:00");
    assert_eq!(v["events"][0]["recurring"], true);
    assert_eq!(v["cached"], false);

    let v = tools::read(call("freebusy"), &f, src).await.unwrap();
    assert_eq!(v["cached"], true);
    assert_eq!(
        v["busy"],
        json!([
            { "start": "2026-12-14T09:30:00+01:00", "end": "2026-12-14T09:45:00+01:00" },
            { "start": "2026-12-15T09:30:00+01:00", "end": "2026-12-15T09:45:00+01:00" },
        ])
    );

    let limited = json!({ "start": "2026-12-14", "end": "2026-12-16", "limit": 1 });
    let v = tools::read(
        tools::Call {
            args: &limited,
            ..call("events")
        },
        &f,
        src,
    )
    .await
    .unwrap();
    assert_eq!(v["events"].as_array().unwrap().len(), 1);
    assert_eq!(v["total"], 3);
    assert!(
        v["capped"][0]
            .as_str()
            .unwrap()
            .contains("the first 1 returned")
    );
}
