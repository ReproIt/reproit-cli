//! Decision 242 (trial 20): `reproit::capturing()` tells a health endpoint
//! whether this process makes captures now. Each state runs the test binary
//! as the app: `app` is an ignored test that runs only when `HEALTH_APP` is
//! set.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Path as Route;
use axum::http::StatusCode;
use axum::routing::get;

mod common;

use common::Killed;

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
            .route("/hang", get(|| tokio::time::sleep(DEADLINE)))
            // Each status is its own failure group, which the sampler takes.
            .route(
                "/fail/{code}",
                get(|Route(code): Route<u16>| async move { StatusCode::from_u16(code).unwrap() }),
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

/// Starts the app in `dir` with `sink` lines in its `[sink]` table and the
/// journal in `journal`. `key`: `REPROIT_REDACT_KEY`, or none. Its stderr
/// goes to `app.log` in `dir`.
fn start(dir: &Path, sink: &str, journal: &Path, key: Option<&str>) -> (Killed, u16) {
    let config = format!("[app]\nstart = \"x\"\n\n[sink]\n{sink}");
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("HEALTH_APP", "1")
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_JOURNAL_DIR", journal)
        .env("REPROIT_DISK_RETRY_MS", "200")
        .env("REPROIT_JOURNAL_KEY", "11".repeat(32))
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_REGION", "us-east-1")
        .env_remove("REPROIT_REDACT_KEY")
        .env_remove("REPROIT_PRIVATE_KEY")
        .stdout(Stdio::null())
        .stderr(
            std::fs::File::options()
                .create(true)
                .append(true)
                .open(dir.join("app.log"))
                .unwrap(),
        );
    if let Some(key) = key {
        command.env("REPROIT_REDACT_KEY", key);
    }
    let mut app = Killed(command.spawn().unwrap());
    let port = common::app_port(dir, &mut app.0);
    (app, port)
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

fn stop(mut app: Killed, port: u16) {
    get_path(port, "/quit");
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = app.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() <= deadline, "the app did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the app failed: {status}");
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
    let closed = common::down_port();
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
/// `capturing()` stayed true. The sink check at start fails, so a spool that
/// cannot be written makes it false before a capture needs the spool. It
/// stays false while a failed upload is dropped, and it is true again when
/// the directory can be written (decision 290).
#[test]
fn capturing_is_false_while_the_spool_cannot_be_written() {
    let project = tempfile::tempdir().unwrap();
    let closed = common::down_port();
    let sink = format!(
        "url = \"s3://caps/p\"\nendpoint = \"http://127.0.0.1:{closed}\"\n{}",
        public_key()
    );
    let journal = project.path().join("journal");
    let (app, port) = start(project.path(), &sink, &journal, Some(REDACT_KEY));
    wait_for(port, "true");
    let spool = journal.join("spool");
    fill(&spool);
    wait_for(port, "false");
    assert_eq!(get_path(port, "/boom").0, 500);
    // Four refused attempts and their pauses take about 1.4 s.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(capturing(port), "false");
    std::fs::remove_file(&spool).unwrap();
    wait_for(port, "true");
    stop(app, port);
}

/// Polls `done` for at most `DEADLINE`.
fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The files in `dir` whose names start with `prefix`.
fn files(dir: &Path, prefix: &str) -> usize {
    let named = |entry: &std::fs::DirEntry| entry.file_name().to_string_lossy().starts_with(prefix);
    std::fs::read_dir(dir).map_or(0, |entries| entries.flatten().filter(named).count())
}

/// The failure captures in the sink. A success with a new path is a capture too.
fn failures(captures: &Path) -> usize {
    files(captures, "f-")
}

/// How often `line` is in the app log.
fn logged(dir: &Path, line: &str) -> usize {
    let log = std::fs::read_to_string(dir.join("app.log")).unwrap_or_default();
    log.matches(line).count()
}

/// The disk fills for the spool: a regular file stands where it should be.
/// The app's disk probe makes the spool folder again every 200 ms, and it can
/// do so between the delete here and the new file. Then the file cannot be
/// made: "Access is denied" on Windows, "Is a directory" on Linux. So the
/// folder moves away in one rename, which a probe file in it cannot stop, and
/// `create_new` makes the file only where nothing is. A folder that the app
/// made in that gap moves away too. Any other error fails the test.
fn fill(spool: &Path) {
    let deadline = Instant::now() + DEADLINE;
    for moved in 0.. {
        if spool.is_dir() {
            let away = spool.with_file_name(format!("spool-away-{moved}"));
            std::fs::rename(spool, &away).unwrap();
            std::fs::remove_dir_all(&away).unwrap();
        }
        let made = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(spool);
        match made {
            Ok(_) => return,
            Err(_) if spool.is_dir() => {
                assert!(Instant::now() < deadline, "the app keeps making the spool");
            }
            Err(error) => panic!("cannot make the spool a file: {error}"),
        }
    }
}

/// Trial 30 (decision 290): a full disk after the journal is made stops only
/// the spool. A failure still reaches the sink, a crash still gives a
/// capture, and `capturing()` is false only while the sink is down too.
#[test]
fn a_full_disk_stops_only_the_spool() {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let (sink, journal) = (dir.join(".reproit"), dir.join("journal"));
    let (captures, spool, key) = (sink.join("captures"), journal.join("spool"), public_key());
    let (app, port) = start(dir, &key, &journal, Some(REDACT_KEY));
    wait_for(port, "true");
    fill(&spool);
    until("the probe", || logged(dir, "cannot write the spool") == 1);
    assert_eq!(capturing(port), "true", "a failure still uploads");
    assert_eq!(get_path(port, "/fail/500").0, 500);
    until("the failure in the sink", || failures(&captures) == 1);
    // The sink goes down too: a failure now is lost, and one line says so.
    let away = dir.join("sink-away");
    std::fs::rename(&sink, &away).unwrap();
    std::fs::write(&sink, "").unwrap();
    assert_eq!(get_path(port, "/fail/501").0, 501);
    assert_eq!(get_path(port, "/fail/502").0, 502);
    wait_for(port, "false");
    // Four refused attempts and their pauses take about 1.4 s per capture.
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(logged(dir, "the spool cannot take captures"), 1);
    // Space returns: the spool keeps a failure until the sink returns.
    std::fs::remove_file(&spool).unwrap();
    wait_for(port, "true");
    assert_eq!(get_path(port, "/fail/503").0, 503);
    until("the spooled failure", || files(&spool, "") > 0);
    restore(&away, &sink);
    // A failure that uploads makes the worker send the spool.
    assert_eq!(get_path(port, "/fail/504").0, 504);
    until("the spool sent", || {
        failures(&captures) == 3 && files(&spool, "") == 0
    });
    crash_while_full(dir, &key, app, port);
}

/// Puts the sink folder `away` back at `sink`, in place of the file there.
/// The worker can make `sink` again between the two steps, with a capture of
/// the spool in it (one run on the Windows VM), so the files of `away` then
/// move into it.
fn restore(away: &Path, sink: &Path) {
    std::fs::remove_file(sink).unwrap();
    if std::fs::rename(away, sink).is_err() {
        move_into(away, sink);
    }
}

fn move_into(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            move_into(&entry.path(), &target);
        } else {
            std::fs::rename(entry.path(), target).unwrap();
        }
    }
    std::fs::remove_dir(from).unwrap();
}

/// The disk fills again, and the app is killed in a request. The next start
/// makes its crash capture from the journal and captures.
fn crash_while_full(dir: &Path, key: &str, mut app: Killed, port: u16) {
    let (captures, journal) = (dir.join(".reproit/captures"), dir.join("journal"));
    fill(&journal.join("spool"));
    until("the second probe", || {
        logged(dir, "cannot write the spool") == 2
    });
    let hung = std::thread::spawn(move || get_path(port, "/hang"));
    std::thread::sleep(Duration::from_secs(1));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    hung.join().unwrap();
    let (next, port) = start(dir, key, &journal, Some(REDACT_KEY));
    until("the crash capture", || failures(&captures) == 4);
    wait_for(port, "true");
    stop(next, port);
}
