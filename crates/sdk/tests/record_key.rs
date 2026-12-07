//! Decision 222 (trial 17): record mode needs `REPROIT_REDACT_KEY`. Without a
//! valid key the app serves as usual, writes no capture and no journal, and
//! stderr has one line that says what to fix. The test binary is also the
//! app: `app` is an ignored test that runs only when `KEY_APP` is set. Decision
//! 231 adds the warning for `REPROIT_PRIVATE_KEY` in the app.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;

const DEADLINE: Duration = Duration::from_secs(30);
/// A valid key: 32 bytes or more.
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

#[test]
#[ignore = "the app process of the record key tests"]
fn app() {
    if std::env::var("KEY_APP").is_err() {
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
            .route("/ok", get(|| async { "ok" }))
            .route(
                "/boom",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
            )
            .route("/quit", get(move || async move { notify.notify_one() }))
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("KEY_PORT").unwrap().parse().unwrap();
        let stop = async move { quit.notified().await };
        reproit::serve(("127.0.0.1", port), router)
            .with_graceful_shutdown(stop)
            .await
            .unwrap();
    });
}

/// Sends a GET and returns the status and the body.
fn get_path(port: u16, path: &str) -> (u16, String) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            let status = response
                .get(9..12)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_owned());
            return (status, body.unwrap_or_default());
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Every file under `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let (mut found, mut dirs) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

/// Runs the app with `key`, sends a success and a failure, and ends it.
/// Returns its stderr and the files it left in its project, the config aside.
fn run(key: Option<&str>, private_key: Option<&str>) -> (String, Vec<PathBuf>) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let public_key = reproit_engine::sink::seal::generate().0;
    let config = format!("[app]\nstart = \"x\"\n\n[sink]\npublic_key = \"{public_key}\"\n");
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("KEY_APP", "1")
        .env("KEY_PORT", port.to_string())
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_JOURNAL_DIR", dir.join("journal"))
        .env_remove("REPROIT_REDACT_KEY")
        .env_remove("REPROIT_REDACT_KEY_FILE")
        .env_remove("REPROIT_PRIVATE_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(key) = key {
        command.env("REPROIT_REDACT_KEY", key);
    }
    if let Some(private_key) = private_key {
        command.env("REPROIT_PRIVATE_KEY", private_key);
    }
    let app = command.spawn().unwrap();
    assert_eq!(get_path(port, "/ok"), (200, "ok".into()));
    assert_eq!(get_path(port, "/boom"), (500, "boom".into()));
    let captured = Instant::now() + DEADLINE;
    while key == Some(REDACT_KEY)
        && !files(&dir.join(".reproit"))
            .iter()
            .any(|path| is_capture(path))
    {
        assert!(Instant::now() < captured, "a valid key records the failure");
        std::thread::sleep(Duration::from_millis(50));
    }
    get_path(port, "/quit");
    let output = app.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let left = files(dir)
        .into_iter()
        .filter(|p| !p.ends_with("reproit.toml"));
    (String::from_utf8(output.stderr).unwrap(), left.collect())
}

fn is_capture(path: &Path) -> bool {
    path.parent().is_some_and(|p| p.ends_with("captures"))
}

#[test]
fn record_mode_stays_off_without_a_valid_redact_key() {
    let fix = "Set it to a random secret of 32 or more bytes, for example from \
               `openssl rand -hex 32`, or set REPROIT_REDACT_KEY_FILE to the mask key file \
               of `reproit init`";
    let short = "k".repeat(31);
    let cases = [
        (None, "REPROIT_REDACT_KEY is not set"),
        (Some(""), "REPROIT_REDACT_KEY is empty"),
        (
            Some(short.as_str()),
            "REPROIT_REDACT_KEY has 31 bytes, below 32",
        ),
    ];
    for (key, problem) in cases {
        let (stderr, left) = run(key, None);
        let line = format!("reproit: record mode is off: {problem}. {fix}");
        assert_eq!(
            stderr.lines().collect::<Vec<_>>(),
            [line.as_str()],
            "{key:?}"
        );
        assert!(
            left.is_empty(),
            "{key:?}: no capture and no journal: {left:?}"
        );
    }
    let (stderr, left) = run(Some(REDACT_KEY), None);
    assert!(left.iter().any(|path| is_capture(path)), "{left:?}");
    assert!(!stderr.contains("REPROIT_PRIVATE_KEY"), "{stderr}");
}

/// Decision 231: the private key opens every capture, so an app that holds it
/// gets one warning. It still records.
#[test]
fn a_private_key_in_the_app_gives_one_warning_and_still_records() {
    let private_key = reproit_engine::sink::seal::generate().1;
    let (stderr, left) = run(Some(REDACT_KEY), Some(&private_key));
    let warning = "reproit: REPROIT_PRIVATE_KEY is set, but the app must not hold it: it opens \
                   every capture. Remove it from the app environment, and keep it only where \
                   you run `reproit fix`. Recording continues.";
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("PRIVATE_KEY"))
        .collect();
    assert_eq!(lines, [warning], "{stderr}");
    assert!(
        !stderr.contains(&private_key),
        "the warning never shows the key"
    );
    assert!(left.iter().any(|path| is_capture(path)), "{left:?}");
}
