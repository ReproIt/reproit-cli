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
        // A close with unread bytes resets the connection, so the body is read too.
        read_body(&mut stream, &head);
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
pub struct Shim(BufReader<TcpStream>);

impl Shim {
    pub fn connect(addr: &str) -> Self {
        let mut shim = Self(BufReader::new(TcpStream::connect(addr).unwrap()));
        shim.frame(&json!({"id": 1, "t": "hello", "sdk": "test", "version": "0"}));
        shim
    }

    pub fn frame(&mut self, frame: &Value) -> Value {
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

/// Reads the body that `head` announces: chunks to the last one, or `content-length` bytes.
fn read_body(stream: &mut TcpStream, head: &str) {
    let mut body = Vec::new();
    if head.contains("transfer-encoding: chunked") {
        let mut byte = [0u8];
        while !body.ends_with(b"\r\n0\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            body.push(byte[0]);
        }
        return;
    }
    let len = head.lines().find_map(|l| l.strip_prefix("content-length: "));
    body.resize(len.and_then(|len| len.parse().ok()).unwrap_or(0), 0);
    let _ = stream.read_exact(&mut body);
}

/// Holds the replay port like the process that took it, answers the first real request with 200
/// (readiness only connects and sends nothing), and exits with the text of a failed bind.
pub fn decoy_then_collide() -> ! {
    let listener = std::net::TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        if read_head(&mut stream).is_empty() {
            continue;
        }
        let _ =
            stream.write_all(b"HTTP/1.1 200 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        break;
    }
    drop(listener);
    eprint!("{NODE_BIND_ERROR}");
    std::process::exit(1)
}

/// How Node reports a taken port. The bind text is more than 5 lines from the end, past the
/// tail that error messages keep.
pub const NODE_BIND_ERROR: &str = "node:events:505\n      throw er; // Unhandled 'error' event\n\
    Error: listen EADDRINUSE: address already in use 127.0.0.1:33503\n\
    \x20   at Server.setupListenHandle [as _listen2] (node:net:2390:16)\n\
    Emitted 'error' event on Server instance at:\n{\n  code: 'EADDRINUSE',\n  errno: -98,\n\
    \x20 syscall: 'listen',\n  address: '127.0.0.1',\n  port: 33503\n}\n\nNode.js v24.24.0\n";

/// A Cloud that answers every request with `status` and `body`. Returns its base URL.
pub fn fake_cloud(status: u16, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let head = read_head(&mut stream);
            eprintln!("HEAD {head:?}");
            let len = head.lines().find_map(|l| l.strip_prefix("content-length: "));
            let len = len.map_or(0, |n| n.trim().parse().unwrap());
            stream.read_exact(&mut vec![0; len]).unwrap();
            let size = body.len();
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n{body}"
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    url
}

/// Replaces `from`, which must be there, in the project config.
pub fn edit_config(dir: &Path, from: &str, to: &str) {
    let path = dir.join(".reproit/config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    assert!(config.contains(from), "no {from} in {config}");
    std::fs::write(path, config.replacen(from, to, 1)).unwrap();
}
