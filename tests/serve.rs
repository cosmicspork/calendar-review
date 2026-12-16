//! `serve` driven over a real socket, as a node drives it: started with the
//! contract's variables, sent contexts signed with the test key, lent a
//! feed's credential pointing at a fake feed on a local port.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::header;
use axum::routing::get;
use calendar_review::contract;
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const BIN: &str = env!("CARGO_BIN_EXE_calendar-review");
const TOKEN: &str = "serve-test-token";

const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n\
BEGIN:VEVENT\r\nUID:review@test\r\nDTSTART:20261216T140000Z\r\nDTEND:20261216T150000Z\r\n\
SUMMARY:Review\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

fn key() -> SigningKey {
    SigningKey::from_bytes(&std::array::from_fn(|i| i as u8 + 1))
}

/// One HTTP/1.1 exchange on the socket: the status and the JSON body.
async fn http(socket: &Path, body: &Value) -> std::io::Result<(u16, Value)> {
    let mut stream = UnixStream::connect(socket).await?;
    let body = body.to_string();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let raw = String::from_utf8_lossy(&raw);
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

struct Plugin {
    _child: Child,
    socket: PathBuf,
    next: u64,
}

impl Plugin {
    async fn start(dir: &Path) -> Self {
        let socket = dir.join("s.sock");
        let child = Command::new(BIN)
            .env_clear()
            .env("TRACON_PLUGIN_TOKEN", TOKEN)
            .env(
                "TRACON_NODE_KEY",
                hex::encode(key().verifying_key().to_bytes()),
            )
            .env("TRACON_CONTRACT", "1")
            .arg("serve")
            .arg("--socket")
            .arg(&socket)
            .arg("--data")
            .arg(dir.join("d"))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let init = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                           "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                                       "clientInfo": { "name": "node", "version": "0" } } });
        loop {
            if let Ok((200, v)) = http(&socket, &init).await {
                assert_eq!(v["result"]["serverInfo"]["name"], "calendar-review");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "initialize did not answer within 30 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self {
            _child: child,
            socket,
            next: 1,
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params });
        let (status, v) = http(&self.socket, &msg).await.unwrap();
        assert_eq!(status, 200);
        v
    }

    async fn call(&mut self, tool: &str, args: Value, ctx: Option<Value>) -> Value {
        let mut params = json!({ "name": tool, "arguments": args });
        if let Some(ctx) = ctx {
            params["_meta"] = json!({ "tracon": ctx });
        }
        self.rpc("tools/call", params).await
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn nonce() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{:032x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A context the node would sign for `tool` with `args`, lending `lent`.
fn signed(tool: &str, args: &Value, lent: Value) -> Value {
    let now = now_ms();
    contract::sign(
        &json!({
            "v": 1, "plugin": "calendar-review", "instance": contract::instance_of(TOKEN),
            "tool": tool, "arguments_sha256": contract::arguments_sha256(Some(args)),
            "caller": { "kind": "agent", "session": "s-1", "harness": "claude" },
            "channel": "personal", "approval_id": null,
            "issued_ms": now - 1_000, "expires_ms": now + 29_000, "nonce": nonce(),
            "credentials": lent,
        }),
        &key(),
    )
}

fn text(result: &Value) -> Value {
    let t = result["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(t).unwrap_or_else(|_| Value::String(t.to_string()))
}

async fn feed_server() -> String {
    let app = Router::new().route(
        "/s3cr3t.ics",
        get(|| async { ([(header::CONTENT_TYPE, "text/calendar")], ICS) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn serve_lists_its_tools_and_reads_a_feed_with_the_credential_lent() {
    let base = feed_server().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("d")).unwrap();
    std::fs::write(
        dir.path().join("d/plugin.toml"),
        "default = \"home\"\n[feeds.home]\n[feeds.work]\nname = \"Work\"\n",
    )
    .unwrap();
    let mut p = Plugin::start(dir.path()).await;

    let listed = p.rpc("tools/list", json!({})).await;
    assert_eq!(
        listed["result"]["tools"],
        json!(calendar_review::mcp::plugin_tools())
    );

    // No context, no call.
    let v = p.call("calendars", json!({}), None).await;
    assert_eq!(v["error"]["code"], -32001);

    let v = p
        .call(
            "calendars",
            json!({}),
            Some(signed("calendars", &json!({}), json!({}))),
        )
        .await;
    let listed = text(&v);
    assert_eq!(listed["default"], "home");
    assert_eq!(listed["feeds"][1]["name"], "Work");

    let args = json!({ "feed": "work", "start": "2026-12-16", "end": "2026-12-17" });
    let lent = json!({ "calendar-work": { "URL": format!("{base}/s3cr3t.ics") } });
    let v = p
        .call(
            "events",
            args.clone(),
            Some(signed("events", &args, lent.clone())),
        )
        .await;
    assert_eq!(v["result"]["isError"], false, "{v}");
    let events = text(&v);
    assert_eq!(events["events"][0]["summary"], "Review");
    assert_eq!(events["events"][0]["start"], "2026-12-16T14:00:00Z");

    let v = p
        .call(
            "freebusy",
            args.clone(),
            Some(signed("freebusy", &args, lent)),
        )
        .await;
    assert_eq!(
        text(&v)["busy"],
        json!([{ "start": "2026-12-16T14:00:00Z", "end": "2026-12-16T15:00:00Z" }])
    );

    // Lent another feed's credential: nothing is read, and the error names
    // the binding, never a URL.
    let other = json!({ "calendar-home": { "URL": format!("{base}/s3cr3t.ics") } });
    let v = p
        .call("events", args.clone(), Some(signed("events", &args, other)))
        .await;
    assert_eq!(v["result"]["isError"], true);
    let said = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(said.contains("calendar-work"), "{said}");
    assert!(!said.contains("s3cr3t"), "{said}");

    let v = p
        .rpc(
            "tracon/preview",
            json!({ "name": "events", "arguments": args,
                    "_meta": { "tracon": signed("events", &args, json!({})) } }),
        )
        .await;
    assert_eq!(v["result"]["previewable"], false);
}

#[tokio::test]
async fn serve_refuses_to_start_outside_a_node() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .env_clear()
        .arg("serve")
        .arg("--socket")
        .arg(dir.path().join("s.sock"))
        .arg("--data")
        .arg(dir.path())
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TRACON_PLUGIN_TOKEN"));
}
