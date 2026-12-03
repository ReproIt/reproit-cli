//! The exit codes of `reproit want`, which a script reads. Trial 13
//! reported exit code 0 for a request that no instance had. The test plays
//! the instance: it writes the capture and its ID to the entry, as the SDK
//! does.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn want(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("want")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let config = "[app]\nstart = \"true\"\n";
    std::fs::write(project.path().join("reproit.toml"), config).unwrap();
    project
}

#[test]
fn want_exits_1_when_no_instance_has_the_request() {
    let project = project();
    let started = Instant::now();
    let output = want(project.path(), &["req-1", "--wait", "10", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(started.elapsed() >= Duration::from_secs(10));
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["capture"], serde_json::Value::Null);
    // The entry is gone, so no instance uploads the request later.
    assert!(!project.path().join(".reproit/wanted/req-1.json").exists());
    // A request ID or a wait that is not valid is an error.
    assert_eq!(want(project.path(), &["bad id"]).status.code(), Some(2));
    let short = want(project.path(), &["req-1", "--wait", "9"]);
    assert_eq!(short.status.code(), Some(2));
}

#[test]
fn want_exits_0_when_an_instance_uploads_the_request() {
    let project = project();
    let sink = project.path().join(".reproit");
    let instance = std::thread::spawn({
        let sink = sink.clone();
        move || {
            let entry = sink.join("wanted/req-2.json");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !entry.exists() {
                assert!(Instant::now() < deadline, "want wrote no entry");
                std::thread::sleep(Duration::from_millis(20));
            }
            std::fs::create_dir_all(sink.join("captures")).unwrap();
            std::fs::write(sink.join("captures/s-1.json"), "{}").unwrap();
            let answer = r#"{"request_id": "req-2", "requested_at_ms": 1, "capture": "s-1"}"#;
            std::fs::write(entry, answer).unwrap();
        }
    });
    let output = want(project.path(), &["req-2", "--wait", "10"]);
    instance.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("request req-2: capture s-1."), "{shown}");
}

#[test]
fn the_want_help_names_the_exit_codes() {
    let help = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(["want", "--help"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&help.stdout);
    for code in ["0 when", "1 when", "2 on an error"] {
        assert!(text.contains(code), "{code}: {text}");
    }
}
