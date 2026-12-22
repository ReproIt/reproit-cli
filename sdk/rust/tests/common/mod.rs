//! An in-test fake control server that speaks the NDJSON protocol, and child test processes.
//! `run_op` and jobs read the env once per process, so their tests run in a new one.

use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub type Frames = Arc<Mutex<Vec<Value>>>;

/// Listens on loopback, keeps every frame, answers hello itself and the rest with `reply`.
pub async fn fake(
    reply: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
) -> (String, Frames) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (frames, reply) = (Frames::default(), Arc::new(reply));
    let seen = frames.clone();
    tokio::spawn(async move {
        loop {
            let (rd, mut wr) = listener.accept().await.unwrap().0.into_split();
            let (seen, reply) = (seen.clone(), reply.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(rd).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    seen.lock().unwrap().push(frame.clone());
                    let hello = (frame["t"] == "hello").then(|| json!({"t": "hello"}));
                    if let Some(mut out) = hello.or_else(|| reply(&frame)) {
                        if out.is_object() {
                            out["id"] = frame["id"].clone();
                        }
                        // A child that exits may be gone before the reply.
                        let _ = wr.write_all(format!("{out}\n").as_bytes()).await;
                    }
                }
            });
        }
    });
    (addr, frames)
}

pub fn record_ok(frame: &Value) -> Option<Value> {
    (frame["t"] != "hello").then(|| json!({"t": "ok"}))
}

/// The `end` frame arrives after the response, so wait for it.
pub async fn frames_of(frames: &Frames, kind: &str, want: usize) -> Vec<Value> {
    for _ in 0..200 {
        let all = frames.lock().unwrap().clone();
        let found: Vec<Value> = all.into_iter().filter(|f| f["t"] == kind).collect();
        if found.len() >= want {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {kind} frame");
}

/// Runs one `child_*` test in a new process and returns how it ended.
pub async fn child_output(test: &str, addr: &str, envs: &[(&str, &str)]) -> Output {
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture"]);
    cmd.env("REPROIT_TEST_CHILD", "1").env("REPROIT_CONTROL", addr);
    cmd.envs(envs.iter().copied()).output().await.unwrap()
}

/// [`child_output`] for a child test that must pass.
pub async fn child(test: &str, addr: &str, envs: &[(&str, &str)]) {
    let out = child_output(test, addr, envs).await;
    let lossy = |bytes| String::from_utf8_lossy(bytes).into_owned();
    assert!(out.status.success(), "{}{}", lossy(&out.stdout), lossy(&out.stderr));
}

pub fn in_child() -> bool {
    std::env::var_os("REPROIT_TEST_CHILD").is_some()
}
