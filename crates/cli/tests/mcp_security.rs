//! What the MCP server must never do for a model: run a command or read outside the project.

use serde_json::{Value, json};

mod common;

fn reproit(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    common::reproit(dir, &[], args)
}

fn mcp_call(dir: &std::path::Path, calls: &[(&str, Value)]) -> Vec<(bool, String)> {
    let requests: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(n, (name, args))| {
            json!({"jsonrpc": "2.0", "id": n, "method": "tools/call",
                   "params": {"name": name, "arguments": args}})
        })
        .collect();
    let out = common::mcp(dir, &[], &requests);
    let reply = |line| -> (bool, String) {
        let reply: Value = serde_json::from_str(line).unwrap();
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        (result["isError"].as_bool().unwrap(), text)
    };
    out.lines().map(reply).collect()
}

/// Regression: the MCP `trace` tool took `name=path:command` and ran the command, so text in a
/// capture could make the model run a shell command.
#[cfg(unix)]
#[tokio::test]
async fn mcp_trace_takes_only_configured_service_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &["init"]).status.success());
    let project = reproit_cli::project::Project::at(dir.to_path_buf()).unwrap();
    let traced = common::failed_capture(1_797_166_490_000, Some("t1"));
    project.store.save(&traced).await.unwrap();
    let system = "[[service]]\nname = \"a\"\npath = \".\"\ncommand = [\"true\"]\n";
    std::fs::write(dir.join(".reproit/system.toml"), system).unwrap();
    let proof = dir.join("proof");
    let exploit = format!("x=.:/bin/sh -c id>{}", proof.display());
    let call = |service: &str| ("trace", json!({"trace_id": "t1", "services": [service]}));
    let calls = [call(&exploit), call("a=."), call("a:sh"), call("ghost"), call("--help")];
    let replies = mcp_call(dir, &calls);
    assert!(!proof.exists(), "the model ran a command: {replies:?}");
    assert_eq!(replies.len(), calls.len());
    for ((is_error, text), want) in
        replies.iter().zip(["no = or :"; 3].iter().chain(&["not a service of", "not a service of"]))
    {
        assert!(*is_error && text.contains(want), "{want}: {text}");
    }
    // The command line keeps the form for people.
    let flag = format!("a=.:/usr/bin/touch {}", proof.display());
    reproit(dir, &["trace", "t1", "--service", &flag]);
    assert!(proof.exists(), "the command of the flag runs");
}

/// Regression: an answer `file` could name any file of the machine, and `keep` stored it.
#[test]
fn mcp_answer_files_stay_inside_the_project() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("project");
    std::fs::create_dir(&dir).unwrap();
    assert!(reproit(&dir, &["init"]).status.success());
    let outside = tmp.path().join("outside.json");
    std::fs::write(&outside, r#"{"status":"OK"}"#).unwrap();
    std::fs::write(dir.join("inside.json"), r#"{"status":"OK"}"#).unwrap();
    let files = vec![
        (outside.display().to_string(), "outside the project"),
        ("../outside.json".to_owned(), "outside the project"),
        ("missing.json".to_owned(), "cannot resolve"),
        // Inside, so the next step runs: there is no such capture.
        ("inside.json".to_owned(), "no capture"),
    ];
    #[cfg(unix)]
    let files = {
        std::os::unix::fs::symlink(&outside, dir.join("link.json")).unwrap();
        [files, vec![("link.json".to_owned(), "outside the project")]].concat()
    };
    let calls: Vec<(&str, Value)> = files
        .iter()
        .map(|(file, _)| {
            let answers = json!([{"key": "redis:get:0b1c2d3e4f5a", "file": file}]);
            ("keep", json!({"id": "f-1797166492921-18bb0d50", "answers": answers}))
        })
        .collect();
    let replies = mcp_call(&dir, &calls);
    assert_eq!(replies.len(), files.len());
    for ((is_error, text), (file, want)) in replies.iter().zip(&files) {
        assert!(*is_error && text.contains(want), "{file} {want}: {text}");
    }
}

/// Regression: the `check` schema left out `answers`, which the tool reads.
#[test]
fn mcp_check_lists_answers_in_its_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let out = common::mcp(tmp.path(), &[], &[request]);
    let reply: Value = serde_json::from_str(out.trim()).unwrap();
    let tools = reply["result"]["tools"].as_array().unwrap();
    let check = tools.iter().find(|t| t["name"] == "check").unwrap();
    assert!(check["inputSchema"]["properties"]["answers"].is_object(), "{check}");
}
