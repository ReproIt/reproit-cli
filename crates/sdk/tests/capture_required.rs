//! Decision 256 (trial 21): with `[capture] required = true` in
//! `reproit.toml`, a start with capture off fails with one line and exit code
//! 78, so the deploy notices. A fault after the start (a full disk, a sink
//! outage, an engine panic) still never stops the app. Without the request
//! the app runs with capture off, as before. The test binary is also the
//! app: `app` is an ignored test that runs only when `REQUIRED_APP` is set.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;

mod common;

const DEADLINE: Duration = Duration::from_secs(30);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";
const REQUIRED: &str = "[capture]\nrequired = true\n";
const KEY_FIX: &str = "Set it to a random secret of 32 or more bytes, for example from \
                       `openssl rand -hex 32`, or set REPROIT_REDACT_KEY_FILE to the mask key \
                       file of `reproit init`";

#[test]
#[ignore = "the app process of the capture required tests"]
fn app() {
    if std::env::var("REQUIRED_APP").is_err() {
        return;
    }
    // Empty: the SDK reads REPROIT_REVISION, so a test can leave it out.
    reproit::init_with_revision("");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let quit = Arc::new(tokio::sync::Notify::new());
        let notify = quit.clone();
        let router = Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route("/boom", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route(
                "/capturing",
                get(|| async { reproit::capturing().to_string() }),
            )
            .route("/quit", get(move || async move { notify.notify_one() }))
            .layer(reproit::Layer::new());
        let listener = common::listen().await;
        let stop = async move { quit.notified().await };
        reproit::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await
            .unwrap();
    });
}

/// The status and body of a GET, once the app listens.
fn get_path(port: u16, path: &str) -> (u16, String) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            let status = response.get(9..12).and_then(|s| s.parse().ok());
            let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_owned());
            return (status.unwrap_or(0), body.unwrap_or_default());
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn public_key() -> String {
    let key = reproit_engine::sink::seal::generate().0;
    format!("public_key = \"{key}\"\n")
}

/// One start of the app: `reproit.toml` is `[app]`, then `sink` as the
/// `[sink]` lines, then `tail`. `env`: changes to a valid environment, where
/// `None` removes the variable.
struct Start<'a> {
    sink: String,
    tail: &'a str,
    env: Vec<(&'static str, Option<String>)>,
}

impl Start<'_> {
    /// A valid start that asks for capture.
    fn required() -> Self {
        Start {
            sink: public_key(),
            tail: REQUIRED,
            env: Vec::new(),
        }
    }

    /// Starts the app and waits until it listens.
    fn start(&self, dir: &Path, journal: &Path) -> (Child, u16) {
        let mut app = self.spawn(dir, journal);
        let port = common::app_port(dir, &mut app);
        (app, port)
    }

    /// Starts the app, which may end before it listens.
    fn spawn(&self, dir: &Path, journal: &Path) -> Child {
        let config = format!(
            "[app]\nstart = \"x\"\n\n[sink]\n{}\n{}",
            self.sink, self.tail
        );
        std::fs::write(dir.join("reproit.toml"), config).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", "app", "--nocapture"])
            .current_dir(dir)
            .env("REQUIRED_APP", "1")
            .env("REPROIT_CONFIG", dir.join("reproit.toml"))
            .env("REPROIT_JOURNAL_DIR", journal)
            .env("REPROIT_DISK_RETRY_MS", "200")
            .env("REPROIT_REDACT_KEY", REDACT_KEY)
            .env("REPROIT_REVISION", "abcdef0")
            .env("AWS_ACCESS_KEY_ID", "test")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .env("AWS_REGION", "us-east-1")
            .env_remove("REPROIT_MODE")
            .env_remove("REPROIT_FAULT")
            .env_remove("REPROIT_PRIVATE_KEY")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command.spawn().unwrap()
    }
}

/// Waits at most `DEADLINE` for the app to end, and kills it after that.
fn wait(mut app: Child) -> Output {
    let deadline = Instant::now() + DEADLINE;
    while app.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = app.kill();
            panic!("the app did not end: {:?}", app.wait_with_output());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    app.wait_with_output().unwrap()
}

/// Ends a running app through `/quit`, and returns its stderr.
fn stop(app: Child, port: u16) -> String {
    get_path(port, "/quit");
    let output = wait(app);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

/// Starts the app, which must fail at start with exactly `line`.
fn fails_with(start: &Start, line: &str) {
    let project = tempfile::tempdir().unwrap();
    let app = start.spawn(project.path(), &project.path().join("journal"));
    let output = wait(app);
    assert_eq!(output.status.code(), Some(78), "{line}: {output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.lines().collect::<Vec<_>>(), [line], "{stderr}");
}

fn stopped(reason: &str) -> String {
    format!(
        "reproit: [capture] required is set, so the app does not start with capture off: \
         {reason}. To run without capture, set REPROIT_MODE=off"
    )
}

#[test]
fn capture_required_fails_the_start_of_each_invalid_config() {
    let key = |value: Option<String>, problem: &str| {
        let mut start = Start::required();
        start.env.push(("REPROIT_REDACT_KEY", value));
        (
            start,
            stopped(&format!("REPROIT_REDACT_KEY {problem}. {KEY_FIX}")),
        )
    };
    let mut cases = vec![
        key(None, "is not set"),
        key(Some(String::new()), "is empty"),
        key(Some("k".repeat(31)), "has 31 bytes, below 32"),
    ];
    let mut no_public_key = Start::required();
    no_public_key.sink = String::new();
    cases.push((
        no_public_key,
        stopped("[sink] public_key is not set in reproit.toml"),
    ));
    let mut unknown_mode = Start::required();
    unknown_mode
        .env
        .push(("REPROIT_MODE", Some("recrod".into())));
    let reason = "REPROIT_MODE is \"recrod\", not record, replay, or off";
    cases.push((unknown_mode, stopped(reason)));
    for (start, line) in &cases {
        fails_with(start, line);
    }
    // The reasons of the engine, which this test does not repeat word by word.
    let mut bad_key = Start::required();
    bad_key.sink = "public_key = \"age1nope\"\n".into();
    let mut no_revision = Start::required();
    no_revision.env.push(("REPROIT_REVISION", None));
    for start in [bad_key, no_revision] {
        let project = tempfile::tempdir().unwrap();
        let app = start.spawn(project.path(), &project.path().join("journal"));
        let output = wait(app);
        assert_eq!(output.status.code(), Some(78), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        assert!(lines[0].starts_with(&stopped("")[..60]), "{stderr}");
    }
}

/// `REPROIT_MODE=off` is the one way to run a project that asks for capture
/// without it, for example in unit tests.
#[test]
fn capture_required_allows_an_explicit_off() {
    let project = tempfile::tempdir().unwrap();
    let mut start = Start::required();
    start.env.push(("REPROIT_REDACT_KEY", None));
    start.env.push(("REPROIT_MODE", Some("off".into())));
    let (app, port) = start.start(project.path(), &project.path().join("journal"));
    assert_eq!(get_path(port, "/ok"), (200, "ok".into()));
    assert_eq!(stop(app, port), "");
}

#[test]
fn capture_required_starts_and_captures_with_a_valid_config() {
    let project = tempfile::tempdir().unwrap();
    let (app, port) = Start::required().start(project.path(), &project.path().join("journal"));
    assert_eq!(get_path(port, "/capturing"), (200, "true".into()));
    assert_eq!(get_path(port, "/boom").0, 500);
    let captures = project.path().join(".reproit").join("captures");
    let deadline = Instant::now() + DEADLINE;
    while std::fs::read_dir(&captures).map_or(0, Iterator::count) == 0 {
        assert!(Instant::now() < deadline, "the failure is not captured");
        std::thread::sleep(Duration::from_millis(100));
    }
    stop(app, port);
}

/// A full disk at start and later, a sink outage, and an engine panic in
/// each request: the app serves through all of them.
#[test]
fn capture_required_never_stops_the_app_after_the_start() {
    let project = tempfile::tempdir().unwrap();
    // A regular file where the journal directory should be: writes fail.
    let blocked = project.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let closed = common::down_port();
    let mut start = Start::required();
    start.sink = format!(
        "url = \"s3://caps/p\"\nendpoint = \"http://127.0.0.1:{closed}\"\n{}",
        public_key()
    );
    let (app, port) = start.start(project.path(), &blocked.join("journal"));
    assert_eq!(get_path(port, "/capturing"), (200, "false".into()));
    for _ in 0..3 {
        assert_eq!(get_path(port, "/ok"), (200, "ok".into()));
        assert_eq!(get_path(port, "/boom").0, 500);
    }
    stop(app, port);

    let project = tempfile::tempdir().unwrap();
    let mut start = Start::required();
    start.env.push(("REPROIT_FAULT", Some("end".into())));
    let (app, port) = start.start(project.path(), &project.path().join("journal"));
    for _ in 0..3 {
        assert_eq!(get_path(port, "/ok"), (200, "ok".into()));
        assert_eq!(get_path(port, "/boom").0, 500);
    }
    stop(app, port);
}

/// Without the request the app runs with capture off and one line, as
/// before (decision 222).
#[test]
fn without_the_request_capture_off_still_runs() {
    let project = tempfile::tempdir().unwrap();
    let mut start = Start::required();
    start.tail = "";
    start.env.push(("REPROIT_REDACT_KEY", None));
    let (app, port) = start.start(project.path(), &project.path().join("journal"));
    assert_eq!(get_path(port, "/ok"), (200, "ok".into()));
    assert_eq!(get_path(port, "/capturing"), (200, "false".into()));
    let line = format!("reproit: record mode is off: REPROIT_REDACT_KEY is not set. {KEY_FIX}");
    assert_eq!(stop(app, port).lines().collect::<Vec<_>>(), [line]);
}
