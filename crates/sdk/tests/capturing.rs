//! Decision 242 (trial 20): `reproit::capturing()` tells a health endpoint
//! whether this process makes captures now. Each state runs the test binary
//! as the app: `app` is an ignored test that runs only when `HEALTH_APP` is
//! set.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;

const DEADLINE: Duration = Duration::from_secs(30);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

#[test]
#[ignore = "the app process of the capturing tests"]
fn app() {
    if std::env::var("HEALTH_APP").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let quit = Arc::new(tokio::sync::Notify::new());
        let notify = quit.clone();
        let router = Router::new()
            .route(
                "/capturing",
                get(|| async { reproit::capturing().to_string() }),
            )
            .route("/boom", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route("/quit", get(move || async move { notify.notify_one() }))
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("HEALTH_PORT").unwrap().parse().unwrap();
        let stop = async move { quit.notified().await };
        reproit::serve(("127.0.0.1", port), router)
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

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Starts the app in `dir` with `sink` lines in its `[sink]` table and the
/// journal in `journal`. `key`: `REPROIT_REDACT_KEY`, or none.
fn start(dir: &Path, sink: &str, journal: &Path, key: Option<&str>) -> (Child, u16) {
    let config = format!("[app]\nstart = \"x\"\n\n[sink]\n{sink}");
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let port = free_port();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("HEALTH_APP", "1")
        .env("HEALTH_PORT", port.to_string())
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_JOURNAL_DIR", journal)
        .env("REPROIT_DISK_RETRY_MS", "200")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_REGION", "us-east-1")
        .env_remove("REPROIT_REDACT_KEY")
        .env_remove("REPROIT_PRIVATE_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(key) = key {
        command.env("REPROIT_REDACT_KEY", key);
    }
    (command.spawn().unwrap(), port)
}

fn capturing(port: u16) -> String {
    let (status, body) = get_path(port, "/capturing");
    assert_eq!(status, 200, "the health route never fails: {body}");
    body
}

/// Asks until the app answers `want`, for at most `DEADLINE`.
fn wait_for(port: u16, want: &str) {
    let deadline = Instant::now() + DEADLINE;
    while capturing(port) != want {
        assert!(Instant::now() < deadline, "capturing() never became {want}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn stop(mut app: Child, port: u16) {
    get_path(port, "/quit");
    let deadline = Instant::now() + DEADLINE;
    while app.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = app.kill();
            panic!("the app did not stop");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn public_key() -> String {
    format!(
        "public_key = \"{}\"\n",
        reproit_engine::sink::seal::generate().0
    )
}

#[test]
fn capturing_is_true_only_while_this_process_makes_captures() {
    let cases = [
        ("on", public_key(), Some(REDACT_KEY), "true"),
        ("no REPROIT_REDACT_KEY", public_key(), None, "false"),
        ("no public key", String::new(), Some(REDACT_KEY), "false"),
    ];
    for (name, sink, key, want) in cases {
        let project = tempfile::tempdir().unwrap();
        let journal = project.path().join("journal");
        let (app, port) = start(project.path(), &sink, &journal, key);
        assert_eq!(capturing(port), want, "{name}");
        stop(app, port);
    }
}

/// Disk full: the journal cannot be made, so the app captures nothing that
/// a crash needs. When the directory can be written again, it captures.
#[test]
fn capturing_is_false_while_the_disk_is_full_and_true_after() {
    let project = tempfile::tempdir().unwrap();
    // A regular file where the journal directory should be: writes fail.
    let blocked = project.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let journal = blocked.join("journal");
    let (app, port) = start(project.path(), &public_key(), &journal, Some(REDACT_KEY));
    assert_eq!(capturing(port), "false");
    std::fs::remove_file(&blocked).unwrap();
    wait_for(port, "true");
    stop(app, port);
}

/// A sink outage keeps it true: the spool keeps each capture until the sink
/// returns.
#[test]
fn capturing_stays_true_while_the_sink_is_down() {
    let project = tempfile::tempdir().unwrap();
    let closed = free_port();
    let sink = format!(
        "url = \"s3://caps/p\"\nendpoint = \"http://127.0.0.1:{closed}\"\n{}",
        public_key()
    );
    let journal = project.path().join("journal");
    let (app, port) = start(project.path(), &sink, &journal, Some(REDACT_KEY));
    assert_eq!(get_path(port, "/boom").0, 500);
    let spooled = Instant::now() + DEADLINE;
    while std::fs::read_dir(journal.join("spool")).map_or(0, Iterator::count) == 0 {
        assert!(Instant::now() < spooled, "the failure is not spooled");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(capturing(port), "true");
    stop(app, port);
}

/// Trial 26: a full disk with the sink down lost a capture while
/// `capturing()` stayed true. A spool that cannot be written makes it false
/// before a capture needs the spool, it stays false while a failed upload is
/// dropped, and it is true again when the directory can be written.
#[test]
fn capturing_is_false_while_the_spool_cannot_be_written() {
    let project = tempfile::tempdir().unwrap();
    let closed = free_port();
    let sink = format!(
        "url = \"s3://caps/p\"\nendpoint = \"http://127.0.0.1:{closed}\"\n{}",
        public_key()
    );
    let journal = project.path().join("journal");
    let (app, port) = start(project.path(), &sink, &journal, Some(REDACT_KEY));
    wait_for(port, "true");
    // A regular file where the spool directory should be: writes fail.
    let spool = journal.join("spool");
    if spool.is_dir() {
        std::fs::remove_dir_all(&spool).unwrap();
    }
    std::fs::write(&spool, "").unwrap();
    wait_for(port, "false");
    assert_eq!(get_path(port, "/boom").0, 500);
    // Four refused attempts and their pauses take about 1.4 s.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(capturing(port), "false");
    std::fs::remove_file(&spool).unwrap();
    wait_for(port, "true");
    stop(app, port);
}
