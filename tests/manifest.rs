//! `tracon-plugin.toml` must mirror what `serve` lists: the node checks it
//! against `tools/list` at start.

use calendar_review::{config, mcp, tools};

fn manifest() -> toml::Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tracon-plugin.toml");
    toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn the_manifest_tools_are_the_ones_serve_lists_and_all_read() {
    let m = manifest();
    let declared: Vec<(String, String)> = m["tool"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                t["hint"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let listed: Vec<(String, String)> = mcp::plugin_tools()
        .iter()
        .map(|t| {
            assert_eq!(t["annotations"]["readOnlyHint"], true, "{}", t["name"]);
            (t["name"].as_str().unwrap().to_string(), "read".to_string())
        })
        .collect();
    assert_eq!(declared, listed);
    let names: Vec<&str> = declared.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, tools::TOOLS);
    for t in m["tool"].as_array().unwrap() {
        assert!(t.get("consequential").is_none(), "{}", t["name"]);
    }
}

#[test]
fn the_manifest_is_contract_1_and_versioned_with_the_crate() {
    let m = manifest();
    assert_eq!(m["name"].as_str(), Some("calendar-review"));
    assert_eq!(m["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(m["contract"].as_integer(), Some(1));
    assert_eq!(
        m["exec"].as_array().unwrap(),
        &[
            toml::Value::from("bin/calendar-review"),
            toml::Value::from("serve")
        ]
    );
    assert_eq!(m["egress"].as_array().map(Vec::len), Some(0));
    // serve takes no --node-socket: nothing calls the node back.
    assert!(m.get("node_methods").is_none());
    // Credentials are lent per call, so the data is never replicated.
    assert!(m.get("replica").is_none());
    assert!(m.get("formats").is_none());
    assert!(m.get("ui").is_none());
}

/// One credential, one binding per feed, chosen by the call's `feed`.
#[test]
fn each_call_is_lent_the_one_feed_it_names() {
    let m = manifest();
    let creds = m["credential"].as_array().unwrap();
    assert_eq!(creds.len(), 1);
    let c = &creds[0];
    assert_eq!(c["name"].as_str(), Some(config::CREDENTIAL));
    assert_eq!(c["pattern"].as_str(), Some("calendar-*"));
    assert_eq!(c["select"].as_str(), Some("feed"));
    assert!(c.get("lend").is_none());
}

/// `select = "feed"` lends a call only the binding its `feed` names, so every
/// tool that reads a feed must take `feed` by that name, or its calls would
/// only ever be lent the default feed's credential.
#[test]
fn every_tool_that_reads_a_feed_takes_the_argument_the_credential_selects_by() {
    let m = manifest();
    let select = m["credential"].as_array().unwrap()[0]["select"]
        .as_str()
        .unwrap()
        .to_string();
    for tool in mcp::plugin_tools() {
        let schema = &tool["inputSchema"];
        if tool["name"] == "calendars" {
            assert!(schema["properties"].get(&select).is_none());
            continue;
        }
        assert_eq!(
            schema["properties"][&select]["type"], "string",
            "{} takes no {select}",
            tool["name"]
        );
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        assert!(
            !required.contains(&select.clone().into()),
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn no_tool_declares_operation_id() {
    for tool in mcp::plugin_tools() {
        assert!(
            tool["inputSchema"]["properties"]
                .get("operation_id")
                .is_none(),
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn every_tool_that_returns_feed_text_says_it_is_untrusted() {
    for tool in mcp::plugin_tools() {
        let name = tool["name"].as_str().unwrap();
        let description = tool["description"].as_str().unwrap();
        if ["events", "freebusy"].contains(&name) {
            assert!(
                description.contains("untrusted data") && description.contains("instructions"),
                "{name}: {description}"
            );
        }
    }
}
