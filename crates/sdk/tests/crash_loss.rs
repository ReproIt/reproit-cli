//! Trial 51 (decision 327): two kills that lost a capture.
//!
//! - A kill while the request body arrives. The begin record came after the
//!   body, so the next start said that no operation was in flight. Now it
//!   makes a crash capture. The body never came, so `reproit <id>` sends the head,
//!   holds the body open as production did, and gives `still_fails`
//!   (decision 328).
//! - A kill soon after a failure while the sink is down. The capture waited
//!   in the upload queue in memory. Now it is in the spool before the
//!   response goes out, and the next start sends it when the sink works.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use reproit_record::{Capture, Replayability, decode_capture};
use serde_json::Value;

mod common;

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

const DEADLINE: Duration = Duration::from_secs(30);
const STARTED: &str = "reproit: an earlier process ended without a clean exit: 1 crash capture";

async fn echo(body: String) -> String {
    body
}

async fn fail() -> (StatusCode, &'static str) {
    (StatusCode::INTERNAL_SERVER_ERROR, "failed")
}

#[test]
#[ignore = "the app process of the crash loss test"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let router = Router::new()
            .route("/echo", post(echo))
            .route("/fail", get(fail));
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

/// A child process that is killed when the test ends, also on a panic.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A project whose sink is the folder `sink`, and the stderr file of the app.
fn project() -> (tempfile::TempDir, PathBuf) {
    let project = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{}\"\n\n[sink]\nurl = \"sink\"\npublic_key = \"{}\"\n",
        start.replace('\\', "\\\\"),
        SEAL.0
    );
    std::fs::write(project.path().join("reproit.toml"), config).unwrap();
    let stderr = project.path().join("stderr");
    (project, stderr)
}

/// Starts the app in `dir`, with its stderr in `stderr`, and returns its port.
fn start(dir: &Path, stderr: &Path) -> (Killed, u16) {
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new(&exe);
    command.args(["--ignored", "--exact", "app", "--nocapture"]);
    command.current_dir(dir).env("REPROIT_MODE", "record");
    command.env("REPROIT_CONFIG", dir.join("reproit.toml"));
    command.env(
        "REPROIT_REDACT_KEY",
        "test-redact-key-0123456789abcdef0123456789abcdef",
    );
    command.env("REPROIT_JOURNAL_DIR", dir.join("journal"));
    // The same key in each start, so the next start opens the journal.
    command.env("REPROIT_JOURNAL_KEY", "11".repeat(32));
    let stderr = std::fs::File::create(stderr).unwrap();
    command.stdout(Stdio::null()).stderr(stderr);
    let mut app = Killed(command.spawn().unwrap());
    let port = common::app_port(dir, &mut app.0);
    (app, port)
}

/// Kills the app as the kernel does, with no chance to clean up.
fn kill(mut app: Killed) {
    app.0.kill().unwrap();
    app.0.wait().unwrap();
}

/// The captures in the sink, opened.
fn captures(dir: &Path) -> Vec<Capture> {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let files = std::fs::read_dir(dir.join("sink/captures"))
        .into_iter()
        .flatten();
    let paths = files.flatten().map(|file| file.path());
    let json = paths.filter(|path| path.extension().is_some_and(|e| e == "json"));
    let open = |path: PathBuf| decode_capture(&opener.open(&std::fs::read(path).unwrap()).unwrap());
    json.map(|path| open(path).unwrap()).collect()
}

fn wait_for_captures(dir: &Path, stderr: &Path) -> Vec<Capture> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let found = captures(dir);
        if !found.is_empty() {
            return found;
        }
        let log = || std::fs::read_to_string(stderr).unwrap_or_default();
        assert!(
            Instant::now() < deadline,
            "no capture in the sink: {}",
            log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_kill_while_the_request_body_arrives_gives_a_crash_capture() {
    let (project, stderr) = project();
    let dir = project.path();
    let (app, port) = start(dir, &stderr);
    let mut request = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let head = "POST /echo HTTP/1.1\r\nhost: x\r\ncontent-type: text/plain\r\n\
                content-length: 1000\r\n\r\npart of the body";
    request.write_all(head.as_bytes()).unwrap();
    // The app reads the head at once, then waits for the rest of the body.
    std::thread::sleep(Duration::from_millis(500));
    kill(app);
    let (_app, _) = start(dir, &stderr);
    let found = wait_for_captures(dir, &stderr);
    let log = std::fs::read_to_string(&stderr).unwrap();
    assert!(log.contains(STARTED), "{log}");
    assert_eq!(found.len(), 1);
    let capture = &found[0];
    assert_eq!(capture.target.name, "POST /echo");
    assert!(capture.crash.is_some());
    assert!(capture.body_missing());
    // The span runs from the request head to the kill, on one clock.
    let span = capture.target.span.unwrap();
    assert!(span.end_us - span.start_us < 30_000_000, "{span:?}");
    assert!(
        !matches!(capture.replayability, Replayability::Incomplete { .. }),
        "{:?}",
        capture.replayability
    );
    let id = capture.id.to_string();
    let output = Command::new(cli())
        .args(["--json", &id, "--no-sandbox"])
        .current_dir(dir)
        .env("REPROIT_PRIVATE_KEY", &SEAL.1)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: Value = serde_json::from_str(&stdout).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(json["verdict"], "still_fails", "{stdout}{stderr}");
}

/// The CLI next to the test binary.
fn cli() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = format!("reproit{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|cli| cli.is_file());
    found.expect("build the CLI first: cargo build -p reproit-cli")
}

#[test]
fn a_kill_after_a_failure_while_the_sink_is_down_keeps_the_capture() {
    let (project, stderr) = project();
    let dir = project.path();
    // A file where the sink folder should be: each upload fails.
    std::fs::write(dir.join("sink"), b"").unwrap();
    let (app, port) = start(dir, &stderr);
    let mut request = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let get = "GET /fail HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
    request.write_all(get.as_bytes()).unwrap();
    let mut response = String::new();
    request.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    // At once, while the upload still retries.
    kill(app);
    let log = std::fs::read_to_string(&stderr).unwrap();
    let spool = std::fs::read_dir(dir.join("journal/spool")).expect(&log);
    let spooled = spool
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "capture"));
    assert_eq!(spooled.count(), 1, "the capture is on disk");
    std::fs::remove_file(dir.join("sink")).unwrap();
    let (_app, _) = start(dir, &stderr);
    let found = wait_for_captures(dir, &stderr);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].target.name, "GET /fail");
    assert!(found[0].crash.is_none());
}
