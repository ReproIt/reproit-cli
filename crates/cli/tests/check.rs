//! Decision 229 (trial 18): `reproit check` with no kept checks proves
//! nothing, so it fails with exit code 2 and names the directory it read. The
//! MCP `check` tool gives the same error.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("reproit.toml"), "[app]\nstart = \"true\"\n").unwrap();
    dir
}

/// The kept checks directory as the CLI finds it. On Unix the current
/// directory is the canonical path (macOS links `/var` to `/private/var`). On
/// Windows it is the path that the test set, with no `\\?\` prefix.
fn kept_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = if cfg!(windows) {
        dir.path().to_path_buf()
    } else {
        dir.path().canonicalize().unwrap()
    };
    root.join("reproit").join("kept")
}

fn reproit(dir: &tempfile::TempDir, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn check_with_no_kept_checks_exits_2_and_names_the_directory() {
    let dir = project();
    let expected = format!("error: no kept checks in {}\n", kept_dir(&dir).display());
    let runs: [&[&str]; 3] = [&["check"], &["check", "--seeded"], &["--json", "check"]];
    // With no directory, then with an empty directory.
    for make_dir in [false, true] {
        if make_dir {
            std::fs::create_dir_all(kept_dir(&dir)).unwrap();
            std::fs::write(kept_dir(&dir).join("notes.txt"), "not a check").unwrap();
        }
        for args in runs {
            let output = reproit(&dir, args, "");
            assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stderr),
                expected,
                "{args:?}"
            );
            assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        }
    }
}

#[test]
fn the_mcp_check_tool_gives_the_same_error() {
    let dir = project();
    let request = r#"{"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "check", "arguments": {}}}"#;
    let output = reproit(&dir, &["mcp"], &format!("{}\n", request.replace('\n', "")));
    assert!(output.status.success(), "{output:?}");
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let error: serde_json::Value = serde_json::from_str(text).unwrap();
    let expected = format!("no kept checks in {}", kept_dir(&dir).display());
    assert_eq!(error["error"], expected.as_str());
}
