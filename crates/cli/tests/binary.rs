//! The real binary in a temp project: `init`, `bugs`, `check`, errors, and the MCP server.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn reproit(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_then_empty_bugs_and_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = reproit(dir, &["init", "--", "node", "server.js"]);
    assert!(out.status.success(), "{out:?}");
    let base = dir.join(".reproit");
    let config = std::fs::read_to_string(base.join("config.toml")).unwrap();
    assert!(config.contains(r#"command = ["node", "server.js"]"#), "{config}");
    let key = std::fs::read_to_string(base.join("local.key")).unwrap();
    assert_eq!(key.trim().len(), 64);
    assert_eq!(mode(&base.join("local.key")), 0o600);
    assert_eq!(mode(&base.join("ca.key")), 0o600);
    let cert = std::fs::read_to_string(base.join("ca.pem")).unwrap();
    let bundle = std::fs::read_to_string(base.join("ca-bundle.pem")).unwrap();
    assert!(cert.contains("BEGIN CERTIFICATE") && bundle.starts_with(&cert));
    let ignore = std::fs::read_to_string(base.join(".gitignore")).unwrap();
    for line in ["local.key", "ca.key", "captures/"] {
        assert!(ignore.lines().any(|l| l == line), "{ignore}");
    }

    // A second init keeps the config and the key. --force replaces only the config.
    std::fs::write(base.join("config.toml"), "[app]\ncommand = [\"x\"]\n").unwrap();
    assert!(reproit(dir, &["init"]).status.success());
    assert!(std::fs::read_to_string(base.join("config.toml")).unwrap().contains("\"x\""));
    assert!(reproit(dir, &["init", "--force"]).status.success());
    assert!(std::fs::read_to_string(base.join("config.toml")).unwrap().contains("[sink]"));
    assert_eq!(std::fs::read_to_string(base.join("local.key")).unwrap(), key);

    // The commands find the project from a subfolder.
    let sub = dir.join("src");
    std::fs::create_dir(&sub).unwrap();
    let out = reproit(&sub, &["bugs"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out).trim(), "no captures");
    let out = reproit(&sub, &["bugs", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json, json!({"bugs": [], "unreadable": []}));

    let out = reproit(&sub, &["check"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).trim(), "PASS (0 checks)");
    let out = reproit(&sub, &["check", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json, json!({"result": "pass", "checks": []}));
}

#[test]
fn errors_exit_two() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // No project at all.
    let out = reproit(dir, &["bugs"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("reproit init"));
    // A project with no key names both key sources.
    assert!(reproit(dir, &["init"]).status.success());
    std::fs::remove_file(dir.join(".reproit/local.key")).unwrap();
    let out = reproit(dir, &["check", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let message = json["message"].as_str().unwrap();
    assert!(message.contains("REPROIT_KEY") && message.contains("local.key"), "{message}");
    // A bad ID and a missing capture.
    assert!(reproit(dir, &["init"]).status.success());
    assert_eq!(reproit(dir, &["keep", "nope"]).status.code(), Some(2));
    let out = reproit(dir, &["f-1797166492921-18bb0d50", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"], "error");
    assert_eq!(reproit(dir, &["frobnicate"]).status.code(), Some(2));
}

#[test]
fn mcp_initialize_list_and_call() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("mcp")
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-03-26", "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "bugs", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
               "params": {"name": "check", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
               "params": {"name": "replay", "arguments": {"id": "bad"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "nope"}),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for request in &requests {
        writeln!(stdin, "{request}").unwrap();
    }
    writeln!(stdin, "not json").unwrap();
    drop(stdin);
    let replies: Vec<Value> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());
    // One reply per request with an id, plus the parse error. The notification gets none.
    assert_eq!(replies.len(), 8, "{replies:#?}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "reproit");
    let names: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["bugs", "replay", "keep", "check"]);
    let text = |reply: &Value| -> Value {
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(text(&replies[2]), json!({"bugs": [], "unreadable": []}));
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(text(&replies[3])["result"], "pass");
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(text(&replies[4])["result"], "error");
    assert_eq!(replies[5]["result"], json!({}));
    assert_eq!(replies[6]["error"]["code"], -32601);
    assert_eq!(replies[7]["error"]["code"], -32700);
}
