//! Record mode keeps no secret on disk: the journal and the spool hold only
//! redacted data, and a clean exit with nothing left deletes the journal.
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `PRIVACY_APP` is set.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use reproit_engine::journal::seal::{self, JournalKey};

const TOKEN: &str = "tok-auth-9f8e7d6c";
const EMAIL: &str = "alice@corp.example";
const PASSWORD: &str = "hunter22-pw";
const ENV_SECRET: &str = "env-api-5ecret-42";
/// The `REPROIT_REDACT_KEY` of the recording app: record mode needs one
/// (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

/// Logs in with a body field rule, and calls an upstream with an
/// environment secret in its URL and in a secret header.
async fn login(headers: HeaderMap, body: String) -> (StatusCode, String) {
    let api = reproit::env::var("PRIVACY_API_TOKEN").unwrap_or_default();
    let upstream = reproit::env::var("PRIVACY_UPSTREAM").unwrap_or_default();
    let client = reproit::http::Client::from(reqwest::Client::new());
    let url = format!("{upstream}/check?key={api}");
    let response = client
        .request(reqwest::Method::GET, &url)
        .header("x-api-key", &api);
    let checked = response.send().await.map_or(0, |r| r.status().as_u16());
    // A hash output is a secret in the journal too.
    let hashed = reproit::crypto::argon2_hash("hunter22").is_ok();
    let has_auth = headers.contains_key("authorization");
    let fail = body.contains("\"fail\":true");
    let status = if fail {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    (status, format!("{checked} {has_auth} {hashed}"))
}

#[test]
#[ignore = "the app process of the journal privacy tests"]
fn app() {
    if std::env::var("PRIVACY_APP").is_err() {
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
            .route("/login", post(login))
            .route("/quit", get(move || async move { notify.notify_one() }))
            .layer(reproit::Layer::new());
        // The app binds a free port itself and names it in a file. A port
        // that the test picks and frees can be taken before the app binds it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write("port.tmp", port.to_string()).unwrap();
        std::fs::rename("port.tmp", "port").unwrap();
        let stop = async move { quit.notified().await };
        reproit::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await
            .unwrap();
    });
}

/// An upstream that answers every request with a JSON body that holds a
/// field the rules redact.
fn upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let body = format!("{{\"email\":\"{EMAIL}\"}}");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = reader.get_mut().write_all(response.as_bytes());
        }
    });
    format!("http://{address}")
}

fn spawn_app(dir: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("PRIVACY_APP", "1")
        .env("PRIVACY_API_TOKEN", ENV_SECRET)
        .env("PRIVACY_UPSTREAM", upstream())
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_JOURNAL_DIR", dir.join("journal"))
        .env(seal::ENV_KEY, JOURNAL_KEY.to_hex())
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The port that the app names when it listens.
fn app_port(dir: &Path, app: &mut Child) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(port) = std::fs::read_to_string(dir.join("port")) {
            return port.parse().unwrap();
        }
        assert!(
            app.try_wait().unwrap().is_none(),
            "the app ended before it listened"
        );
        assert!(Instant::now() < deadline, "app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends one request and returns the status.
fn send(port: u16, request: &str) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            return response
                .get(9..12)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
        assert!(Instant::now() < deadline, "app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn login_request(fail: bool) -> String {
    let body = format!("{{\"email\":\"{EMAIL}\",\"password\":\"{PASSWORD}\",\"fail\":{fail}}}");
    format!(
        "POST /login HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {TOKEN}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Runs the app with `config`, sends the requests, and ends it cleanly.
/// Returns the directory, which the files go with, and every file left in the
/// journal directory.
fn run(config: &str, requests: &[String]) -> (tempfile::TempDir, Vec<PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let files = run_in(dir.path(), config, requests);
    (dir, files)
}

/// `run` in `dir`, which keeps what the app wrote there.
fn run_in(dir: &Path, config: &str, requests: &[String]) -> Vec<PathBuf> {
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let mut app = spawn_app(dir);
    let port = app_port(dir, &mut app);
    for request in requests {
        send(port, request);
    }
    send(
        port,
        "GET /quit HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = app.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the app did not end");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the app failed: {status}");
    let mut files = Vec::new();
    let mut dirs = vec![dir.join("journal")];
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

const RULES: &str = "[redact]\nfields = [\"$.email\", \"$.password\"]\n";

/// A key pair made at run time, so no private key is committed.
static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// The key that the test gives the app, so the test can open its journal.
static JOURNAL_KEY: std::sync::LazyLock<JournalKey> =
    std::sync::LazyLock::new(|| JournalKey::random().unwrap());

/// The file as text. A spool file is the store key, a newline, and the sealed
/// capture, so the check reads the opened capture too. A journal is sealed,
/// so the check reads its opened records too.
fn plain(path: &PathBuf) -> String {
    let bytes = std::fs::read(path).unwrap();
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if path.extension().is_some_and(|ext| ext == "journal") {
        assert!(!text.contains("POST /login"), "the journal is sealed");
        let records = reproit_engine::journal::record_texts(&bytes, &JOURNAL_KEY).unwrap();
        text.push_str(&records.concat());
    }
    if path.extension().is_some_and(|ext| ext == "capture") {
        let at = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
        let opener = reproit_engine::sink::seal::Opener::parse(Some(&KEYS.1)).unwrap();
        text.push_str(&String::from_utf8(opener.open(&bytes[at..]).unwrap()).unwrap());
    }
    text
}

#[test]
fn the_journal_and_the_spool_hold_no_secret() {
    // The sink is a file, so every upload fails and the capture is spooled.
    let config = format!(
        "[app]\nstart = \"x\"\n[sink]\nurl = \"reproit.toml\"\npublic_key = \"{}\"\n{RULES}",
        KEYS.0
    );
    let (_dir, files) = run(&config, &[login_request(false), login_request(true)]);
    let ext = |path: &PathBuf| path.extension().unwrap().to_string_lossy().into_owned();
    let kinds: Vec<String> = files.iter().map(ext).collect();
    assert!(
        kinds.contains(&"journal".to_owned()),
        "a spool keeps the journal: {kinds:?}"
    );
    assert!(
        kinds.contains(&"capture".to_owned()),
        "the failure is spooled: {kinds:?}"
    );
    for path in &files {
        let text = plain(path);
        for secret in [TOKEN, EMAIL, PASSWORD, ENV_SECRET] {
            assert!(!text.contains(secret), "{secret} in {}", path.display());
        }
        for (at, _) in text.match_indices("$argon2id$") {
            let hash = text[at..].split('"').next().unwrap();
            let masked = reproit_engine::redact::is_masked(hash);
            assert!(masked, "{hash} in {}", path.display());
        }
        if ext(path) == "journal" {
            assert!(text.contains("POST /login"), "the requests are journaled");
            assert!(text.contains("argon2_hash"), "the hash is journaled");
            let begin = text.find("\"t\":\"begin\",\"id\":\"h0\"").unwrap();
            let record: String = text[begin..].chars().take(2000).collect();
            assert!(record.contains("redacted-"), "{record}");
        }
    }
}

#[test]
fn a_clean_exit_with_nothing_left_deletes_the_journal() {
    let config = format!("[app]\nstart = \"x\"\n{RULES}");
    let (_dir, files) = run(&config, &[login_request(false)]);
    let journals = files.iter().filter(|p| p.extension().unwrap() == "journal");
    assert_eq!(journals.count(), 0, "{files:?}");
}

fn open(path: &Path) -> (reproit_record::Capture, String) {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&KEYS.1)).unwrap();
    let bytes = opener.open(&std::fs::read(path).unwrap()).unwrap();
    let capture = reproit_record::decode_capture(&bytes).unwrap();
    (capture, String::from_utf8(bytes).unwrap())
}

/// At `[record] sample = 0.0` the first request does not record, and a
/// failure is still captured: incomplete, with no effects and no secret.
/// Then its route records in full, so the next request is a new success path.
#[test]
fn at_sample_zero_a_failure_is_still_captured() {
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        "[app]\nstart = \"x\"\n[sink]\nurl = \"caps\"\npublic_key = \"{}\"\n\
         [record]\nsample = 0.0\n{RULES}",
        KEYS.0
    );
    let requests = [
        login_request(false),
        login_request(true),
        login_request(false),
    ];
    run_in(dir.path(), &config, &requests);
    let captures = std::fs::read_dir(dir.path().join("caps/captures")).unwrap();
    let mut captures: Vec<PathBuf> = captures.map(|entry| entry.unwrap().path()).collect();
    captures.sort();
    let [failure, success] = &captures[..] else {
        panic!("the failure and one success: {captures:?}");
    };
    let (capture, text) = open(failure);
    assert_eq!(capture.label, reproit_record::Label::Failure);
    let reason = reproit_engine::sample::NOT_SAMPLED.to_owned();
    let incomplete = reproit_record::Replayability::Incomplete { reason };
    assert_eq!(capture.replayability, incomplete);
    assert_eq!(capture.target.name, "POST /login");
    assert_eq!(capture.expected.status, 500);
    assert!(capture.target.effects.is_empty() && capture.prefix.is_empty());
    for secret in [TOKEN, EMAIL, PASSWORD, ENV_SECRET] {
        assert!(!text.contains(secret), "{secret} in the capture");
    }
    let (capture, _) = open(success);
    assert_eq!(capture.label, reproit_record::Label::Success);
    let complete = reproit_record::Replayability::Complete;
    assert_eq!(capture.replayability, complete);
    assert_ne!(capture.target.effects.len(), 0);
}
