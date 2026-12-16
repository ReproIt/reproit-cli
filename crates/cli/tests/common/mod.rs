//! Helpers that the tests of the real binary share.
// Each test crate uses a subset of these.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use reproit_record::{Body, Capture, CaptureId, FORMAT, Ticks};
use serde_json::json;

/// Runs `reproit` in `dir` with the extra `env`. `REPROIT_KEY` of the caller never leaks in.
pub fn reproit(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// Feeds `reproit mcp` one JSON-RPC request per line, then closes stdin. Returns its stdout.
pub fn mcp(dir: &Path, env: &[(&str, &str)], requests: &[impl std::fmt::Display]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("mcp")
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert!(child.wait().unwrap().success());
    out
}

/// Stdout then stderr.
pub fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// A failed `GET /x` capture recorded at `ms`, with no calls.
pub fn failed_capture(ms: u64, trace_id: Option<&str>) -> Capture {
    let request = json!({"headers": [], "body": Body::default(), "method": "GET", "target": "/x"});
    serde_json::from_value(json!({"format": FORMAT, "id": CaptureId::new(ms, 1),
        "recorded_at_ms": ms, "op_id": "op", "request": request,
        "outcome": {"status": 500, "error": null}, "effects": [], "boot": [], "support": [],
        "ticks": Ticks::default(), "trace_id": trace_id}))
    .unwrap()
}
