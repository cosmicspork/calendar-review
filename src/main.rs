use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use serde_json::{Map, Value, json};

use calendar_review::config::{self, Config};
use calendar_review::fetch::{Fetcher, Source};
use calendar_review::tools;

/// Calendars for agents: reads ICS feeds, expands recurring events, and
/// answers free/busy. It never writes to a calendar.
///
/// Standalone, the feeds come from config.toml in
/// $XDG_CONFIG_HOME/calendar-review (or ~/.config/calendar-review), and each
/// feed's URL and optional bearer token from the environment:
/// CALENDAR_REVIEW_<FEED>_URL and CALENDAR_REVIEW_<FEED>_TOKEN, the feed name
/// upper-cased with anything but letters and digits as `_`. Every command
/// answers in JSON.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Common {
    /// The configuration file, in place of config.toml in
    /// $XDG_CONFIG_HOME/calendar-review (or ~/.config/calendar-review).
    #[arg(long, env = "CALENDAR_REVIEW_CONFIG")]
    config: Option<PathBuf>,
}

#[derive(Args)]
struct Window {
    #[command(flatten)]
    common: Common,
    /// The feed to read; the configured default unless given.
    #[arg(long)]
    feed: Option<String>,
    /// Start of the window: YYYY-MM-DD, YYYY-MM-DDTHH:MM (in --tz) or RFC
    /// 3339; the start of today unless given.
    #[arg(long)]
    start: Option<String>,
    /// End of the window, exclusive; 7 days after the start unless given, at
    /// most 62.
    #[arg(long)]
    end: Option<String>,
    /// The IANA time zone to show times in; the feed's unless given.
    #[arg(long)]
    tz: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// List the configured feeds. Nothing is fetched.
    Calendars {
        #[command(flatten)]
        common: Common,
    },
    /// The events of one feed in a window, recurring series expanded.
    Events {
        #[command(flatten)]
        window: Window,
        /// At most 500, 100 unless given.
        #[arg(long)]
        limit: Option<u64>,
    },
    /// When one feed is busy in a window, as merged intervals.
    Freebusy {
        #[command(flatten)]
        window: Window,
    },
    /// Serve the Tracon plugin contract on a Unix socket.
    Serve {
        #[arg(long)]
        socket: PathBuf,
        /// This instance's data directory; its plugin.toml names the feeds.
        #[arg(long)]
        data: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("calendar-review: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).expect("JSON serializes")
    );
}

impl Common {
    fn load(&self) -> Result<(PathBuf, Config), String> {
        let path = match &self.config {
            Some(p) => p.clone(),
            None => config::standalone_dir(|k| std::env::var(k).ok())?.join("config.toml"),
        };
        let c = Config::load(&path)?;
        Ok((path, c))
    }
}

/// The feed's source from the environment.
fn env_source(feed: &str) -> Result<Source, String> {
    let var = |field: &str| {
        std::env::var(config::source_env(feed, field))
            .ok()
            .filter(|v| !v.is_empty())
    };
    if var("URL").is_none() {
        return Err(format!(
            "no URL for feed {feed}: set {} (and {}, when the feed takes a bearer token) in the \
             environment",
            config::source_env(feed, "URL"),
            config::source_env(feed, "TOKEN"),
        ));
    }
    Source::from_fields(feed, var)
}

async fn read(tool: &str, w: Window, limit: Option<u64>) -> Result<(), String> {
    let (_, c) = w.common.load()?;
    if let Some(f) = &w.feed {
        config::feed_name(f)?;
    }
    let mut args = Map::new();
    for (k, v) in [("start", w.start), ("end", w.end), ("tz", w.tz)] {
        if let Some(v) = v {
            args.insert(k.into(), json!(v));
        }
    }
    if let Some(l) = limit {
        args.insert("limit".into(), json!(l));
    }
    let args = Value::Object(args);
    let call = tools::Call {
        tool,
        config: &c,
        feed: w.feed.as_deref(),
        args: &args,
        now: chrono::Utc::now(),
    };
    let fetcher = Fetcher::new()?;
    let answer = tools::read(call, &fetcher, env_source).await?;
    print(&answer);
    Ok(())
}

async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Calendars { common } => {
            let (path, c) = common.load()?;
            let mut v = tools::calendars(&c);
            v["config"] = json!(path.display().to_string());
            for f in v["feeds"].as_array_mut().into_iter().flatten() {
                let name = f["feed"].as_str().unwrap_or_default().to_string();
                f["source_env"] = json!(
                    config::SOURCE_FIELDS
                        .iter()
                        .map(|field| config::source_env(&name, field))
                        .collect::<Vec<_>>()
                );
            }
            print(&v);
            Ok(())
        }
        Command::Events { window, limit } => read("events", window, limit).await,
        Command::Freebusy { window } => read("freebusy", window, None).await,
        Command::Serve { socket, data } => {
            #[cfg(unix)]
            return calendar_review::serve::run(&socket, &data).await;
            #[cfg(not(unix))]
            return Err(format!("serve needs Unix sockets ({socket:?}, {data:?})"));
        }
    }
}
