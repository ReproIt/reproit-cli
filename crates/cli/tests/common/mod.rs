//! Helpers that the tests of the real binary share.
// Each test crate uses a subset of these.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use reproit_record::{Body, Capture, CaptureId, FORMAT, Ticks};
use serde_json::{Value, json};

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

/// The argv of `reproit <list>`, program name first.
pub fn args(list: &[&str]) -> Vec<String> {
    std::iter::once("reproit").chain(list.iter().copied()).map(str::to_owned).collect()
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

/// The loop of a test app: up to `connections` replayed `GET /x` requests on `PORT`. Each gets
/// a shim `start`, then `answer` takes its reply and gives the status, the `end` outcome (none:
/// no `end`), and the body.
pub fn serve(connections: usize, mut answer: impl FnMut(&Value) -> (u16, Option<Value>, String)) {
    let var = |name: &str| std::env::var(name).unwrap();
    let mut control = Shim::connect(&var("REPROIT_CONTROL"));
    let listener = TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    for stream in listener.incoming().take(connections) {
        let mut stream = stream.unwrap();
        let head = read_head(&mut stream);
        let op = head.lines().find_map(|l| l.strip_prefix("x-reproit-op: ")).map(str::to_owned);
        let Some(op) = op else { continue };
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        let (status, outcome, body) =
            answer(&control.frame(&json!({"id": 2, "t": "start", "op": op, "req": req})));
        if let Some(outcome) = outcome {
            control.frame(&json!({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}}));
        }
        let len = body.len();
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n{body}"
        );
        let _ = stream.write_all(reply.as_bytes());
    }
}

/// The number after the app's `--port` argument, which replay sets to its free port.
pub fn app_port() -> u16 {
    let args: Vec<String> = std::env::args().collect();
    args[args.iter().position(|a| a == "--port").unwrap() + 1].parse().unwrap()
}

/// The shim side of the control protocol. `frame` returns the reply.
struct Shim(BufReader<TcpStream>);

impl Shim {
    fn connect(addr: &str) -> Self {
        let mut shim = Self(BufReader::new(TcpStream::connect(addr).unwrap()));
        shim.frame(&json!({"id": 1, "t": "hello", "sdk": "test", "version": "0"}));
        shim
    }

    fn frame(&mut self, frame: &Value) -> Value {
        writeln!(self.0.get_mut(), "{frame}").unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

/// The request head, lowercase.
pub fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).to_ascii_lowercase()
}
