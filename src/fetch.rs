//! Fetching a feed: one GET per call, answered from a short in-memory cache
//! while the process lives. A feed's URL can be all it takes to read the
//! calendar, so it is handled as a secret: never logged, never in an error,
//! never a cache key in the clear. Errors name the feed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::Url;
use rustls::{ClientConfig, RootCertStore};
use sha2::{Digest, Sha256};

use crate::config::WindowQuery;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest feed read. A busy calendar of several years is a few MiB.
pub const MAX_BODY: usize = 16 * 1024 * 1024;
/// How long a fetched feed answers again without being fetched.
pub const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_ENTRIES: usize = 32;
const REDIRECTS: usize = 5;

/// Where a feed is read from: its credential's fields.
#[derive(Clone)]
pub struct Source {
    pub url: String,
    pub token: Option<String>,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("url", &"<secret>")
            .field("token", &self.token.as_ref().map(|_| "<secret>"))
            .finish()
    }
}

impl Source {
    /// A source from a credential's fields: `URL`, and `TOKEN` when set.
    pub fn from_fields(feed: &str, get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let url = get("URL")
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| format!("feed {feed}'s credential has no URL"))?;
        let token = get("TOKEN").filter(|t| !t.is_empty());
        Ok(Self {
            url: url.trim().to_string(),
            token,
        })
    }
}

/// A fetched feed's text, and whether the cache answered.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub body: Arc<String>,
    pub cached: bool,
}

/// When a feed was fetched, and its text.
type Entry = (Instant, Arc<String>);

pub struct Fetcher {
    /// Follows redirects: for a feed read by its URL alone.
    open: reqwest::Client,
    /// Follows none, so a token goes only where the URL says.
    bearer: reqwest::Client,
    cache: Mutex<HashMap<[u8; 32], Entry>>,
}

fn tls() -> Result<ClientConfig, String> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        // A system store can hold a certificate rustls cannot use; the
        // others still serve.
        let _ = roots.add(cert);
    }
    // ring rather than aws-lc-rs, which needs a C toolchain to build; it
    // lacks only the post-quantum key exchange the deprecation is about.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))
        .map(|b| b.with_root_certificates(roots).with_no_client_auth())
}

fn client(redirects: reqwest::redirect::Policy) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls()?)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(CALL_TIMEOUT)
        // A proxy from the environment would see the URL; the feed is
        // fetched only from where it says.
        .no_proxy()
        .redirect(redirects)
        .user_agent(concat!("calendar-review/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("HTTP client: {}", e.without_url()))
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The URL a fetch asks for: the feed's own, `webcal://` read as
/// `https://`, with the window added as `query` names it.
pub fn request_url(
    feed: &str,
    source: &Source,
    query: Option<&WindowQuery>,
    window: (DateTime<Utc>, DateTime<Utc>),
) -> Result<Url, String> {
    let raw = &source.url;
    let raw = match raw.get(..9) {
        Some(p) if p.eq_ignore_ascii_case("webcal://") => format!("https://{}", &raw[9..]),
        _ => raw.clone(),
    };
    let not_url = || format!("feed {feed}'s URL is not an http:// or https:// URL");
    let mut url = Url::parse(&raw).map_err(|_| not_url())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(not_url());
    }
    if let Some(q) = query {
        url.query_pairs_mut()
            .append_pair(&q.start, &stamp(window.0))
            .append_pair(&q.end, &stamp(window.1));
    }
    Ok(url)
}

impl Fetcher {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            open: client(reqwest::redirect::Policy::limited(REDIRECTS))?,
            bearer: client(reqwest::redirect::Policy::none())?,
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn cached(&self, key: &[u8; 32]) -> Option<Arc<String>> {
        let cache = self.cache.lock().unwrap();
        cache
            .get(key)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, body)| body.clone())
    }

    fn keep(&self, key: [u8; 32], body: Arc<String>) {
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_ENTRIES
            && let Some(oldest) = cache.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| *k)
        {
            cache.remove(&oldest);
        }
        cache.insert(key, (Instant::now(), body));
    }

    /// The feed's text: fetched, or from the cache when the same URL was
    /// fetched with the same token within [`CACHE_TTL`].
    pub async fn fetch(
        &self,
        feed: &str,
        source: &Source,
        query: Option<&WindowQuery>,
        window: (DateTime<Utc>, DateTime<Utc>),
    ) -> Result<Fetched, String> {
        let url = request_url(feed, source, query, window)?;
        let mut h = Sha256::new();
        h.update((url.as_str().len() as u64).to_be_bytes());
        h.update(url.as_str());
        h.update(source.token.as_deref().unwrap_or_default());
        let key: [u8; 32] = h.finalize().into();
        if let Some(body) = self.cached(&key) {
            return Ok(Fetched { body, cached: true });
        }
        let body = Arc::new(self.get(feed, source, url).await?);
        self.keep(key, body.clone());
        Ok(Fetched {
            body,
            cached: false,
        })
    }

    async fn get(&self, feed: &str, source: &Source, url: Url) -> Result<String, String> {
        let client = if source.token.is_some() {
            &self.bearer
        } else {
            &self.open
        };
        let mut req = client.get(url).header("Accept", "text/calendar, */*;q=0.1");
        if let Some(t) = &source.token {
            req = req.bearer_auth(t);
        }
        // reqwest's errors can carry the URL; only their kind is said.
        let mut res = req.send().await.map_err(|e| {
            if e.is_timeout() {
                format!(
                    "feed {feed} did not answer within {} s",
                    CALL_TIMEOUT.as_secs()
                )
            } else if e.is_connect() {
                format!("feed {feed} could not be reached (connection or TLS failed)")
            } else if e.is_redirect() {
                format!("feed {feed} redirected more than {REDIRECTS} times")
            } else {
                format!("feed {feed} could not be fetched")
            }
        })?;
        let status = res.status();
        if status.is_redirection() {
            return Err(format!(
                "feed {feed} answered HTTP {} (a redirect); a feed with a TOKEN is not \
                 followed elsewhere, so give its final URL",
                status.as_u16()
            ));
        }
        if !status.is_success() {
            let hint = match status.as_u16() {
                401 | 403 => ": the URL or TOKEN was refused",
                404 | 410 => ": nothing at that URL (a private link may have been reset)",
                423 => ": the service is locked until its operator unlocks it",
                _ => "",
            };
            return Err(format!(
                "feed {feed} answered HTTP {}{hint}",
                status.as_u16()
            ));
        }
        if res.content_length().is_some_and(|n| n > MAX_BODY as u64) {
            return Err(too_large(feed));
        }
        let kind = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii_graphic())
                    .take(64)
                    .collect::<String>()
            });
        let mut bytes = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|_| format!("feed {feed} stopped answering part way"))?
        {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Err(too_large(feed));
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !text
            .trim_start_matches('\u{feff}')
            .trim_start()
            .get(..15)
            .is_some_and(|s| s.eq_ignore_ascii_case("BEGIN:VCALENDAR"))
        {
            return Err(format!(
                "feed {feed} did not answer with a calendar (content type {})",
                kind.as_deref().unwrap_or("not given")
            ));
        }
        Ok(text)
    }
}

fn too_large(feed: &str) -> String {
    format!(
        "feed {feed} answered with more than {} MiB; nothing was read",
        MAX_BODY / 1024 / 1024
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn source(url: &str) -> Source {
        Source {
            url: url.into(),
            token: None,
        }
    }

    #[test]
    fn the_window_is_added_as_the_feed_asks() {
        let window = (at("2026-12-14T00:00:00Z"), at("2026-12-21T00:00:00Z"));
        let q = WindowQuery {
            start: "start".into(),
            end: "end".into(),
        };
        let url = request_url(
            "w",
            &source("http://127.0.0.1:9/v1/calendars/c1/events?format=ics"),
            Some(&q),
            window,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:9/v1/calendars/c1/events?format=ics\
             &start=2026-12-14T00%3A00%3A00Z&end=2026-12-21T00%3A00%3A00Z"
        );
        let url = request_url(
            "w",
            &source("webcal://calendar.example/p/x.ics"),
            None,
            window,
        )
        .unwrap();
        assert_eq!(url.as_str(), "https://calendar.example/p/x.ics");
    }

    #[test]
    fn a_bad_url_is_refused_without_repeating_it() {
        let window = (at("2026-12-14T00:00:00Z"), at("2026-12-21T00:00:00Z"));
        for bad in [
            "ftp://calendar.example/secret-path",
            "secret-path",
            "file:///secret-path",
        ] {
            let e = request_url("home", &source(bad), None, window).unwrap_err();
            assert!(e.contains("feed home"), "{e}");
            assert!(!e.contains("secret-path"), "{e}");
        }
        let s = Source {
            url: "https://calendar.example/secret-path".into(),
            token: Some("secret-token".into()),
        };
        let shown = format!("{s:?}");
        assert!(
            !shown.contains("secret-path") && !shown.contains("secret-token"),
            "{shown}"
        );
    }
}
