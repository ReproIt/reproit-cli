//! `reproit remove --subject` against captures that a real app recorded into
//! a dir sink with a deployment key. One person is in another user's failure
//! through its prefix, and the remove finds that capture too. The test
//! binary is also the app: `app` is an ignored test that runs only when
//! `SUBJECT_APP` is set.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use reproit_record::{Body, Capture, Input, decode_capture};

const KEY: &str = "redact-key-of-the-deployment-0123456789";
const DEADLINE: Duration = Duration::from_secs(30);

async fn login(body: String) -> StatusCode {
    if body.contains("\"fail\":true") {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    }
}

#[test]
#[ignore = "the app process of the subject deletion test"]
fn app() {
    if std::env::var("SUBJECT_APP").is_err() {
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
        let port: u16 = std::env::var("SUBJECT_PORT").unwrap().parse().unwrap();
        let stop = async move { quit.notified().await };
        reproit::serve(("127.0.0.1", port), router)
            .with_graceful_shutdown(stop)
            .await
            .unwrap();
    });
}

fn send(port: u16, request: &str) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.write_all(request.as_bytes()).unwrap();
            let _ = stream.read_to_string(&mut String::new());
            return;
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn login_request(email: &str, fail: bool) -> String {
    let body = format!("{{\"email\":\"{email}\",\"fail\":{fail}}}");
    format!(
        "POST /login HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Runs one app process that sends `logins` (email, fail) and ends cleanly,
/// so the upload queue drains into the sink. Each login uploads a capture,
/// and the next login waits for it: the response can reach the client
/// before the operation ends, and only an ended operation is in the prefix.
fn record(dir: &Path, key: Option<&str>, logins: &[(&str, bool)]) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("SUBJECT_APP", "1")
        .env("SUBJECT_PORT", port.to_string())
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_JOURNAL_DIR", dir.join("journal"))
        .env_remove("REPROIT_REDACT_KEY")
        .stdout(Stdio::null());
    if let Some(key) = key {
        command.env("REPROIT_REDACT_KEY", key);
    }
    let mut app = command.spawn().unwrap();
    for (email, fail) in logins {
        let count = stored(dir).len();
        send(port, &login_request(email, *fail));
        let deadline = Instant::now() + DEADLINE;
        while stored(dir).len() == count {
            assert!(Instant::now() < deadline, "no capture of {email}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    send(
        port,
        "GET /quit HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
    );
    let deadline = Instant::now() + DEADLINE;
    while app.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the app did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A key pair made at run time, so no private key is committed.
static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

fn reproit(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env("REPROIT_REDACT_KEY", KEY)
        .env("REPROIT_PRIVATE_KEY", &SEAL.1)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "reproit {args:?}: {stderr}");
    output
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Every raw capture in the sink, by its key.
fn stored(dir: &Path) -> Vec<(String, Capture)> {
    let mut found = Vec::new();
    for prefix in ["captures", "triaged"] {
        let entries = std::fs::read_dir(dir.join("sink").join(prefix)).into_iter();
        for path in entries.flatten().map(|entry| entry.unwrap().path()) {
            if path.extension().is_some_and(|ext| ext == "json") {
                let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
                let plain = opener.open(&std::fs::read(&path).unwrap()).unwrap();
                let capture = decode_capture(&plain).unwrap();
                let name = path.file_name().unwrap().to_string_lossy();
                found.push((format!("{prefix}/{name}"), capture));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// The masked email of the target request.
fn target_email(capture: &Capture) -> Option<String> {
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &capture.target.input
    else {
        return None;
    };
    value["email"].as_str().map(str::to_owned)
}

fn now_ms() -> u64 {
    let elapsed = std::time::UNIX_EPOCH.elapsed().unwrap();
    u64::try_from(elapsed.as_millis()).unwrap()
}

#[test]
fn remove_subject_deletes_every_capture_that_holds_the_person_and_no_other() {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let config = format!(
        "[app]\nstart = \"x\"\n\n[sink]\nkind = \"dir\"\nurl = \"sink\"\npublic_key = \"{}\"\n\n\
         [redact]\nfields = [\"$.email\"]\n",
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    // Alice's success is in the prefix of Bob's failure. Each process also
    // uploads the new success path of /quit, whose prefix holds the logins.
    let logins = [("alice@corp.io", false), ("bob@corp.io", true)];
    record(dir, Some(KEY), &logins);
    let first_run_end_ms = now_ms();
    record(dir, Some(KEY), &[("carol@corp.io", true)]);
    record(dir, None, &[("dave@corp.io", true)]);
    let all = stored(dir);
    let first: Vec<&(String, Capture)> = (all.iter())
        .filter(|(_, c)| c.captured_at_ms <= first_run_end_ms)
        .collect();
    let mut ok = first.iter().filter(|(_, c)| c.target.outcome.status == 200);
    let alice = ok.find_map(|(_, c)| target_email(c)).unwrap();
    let hex = alice.strip_prefix("redacted-").unwrap()[..32].to_owned();
    // Alice is a subject of every capture of the first process, and of no other.
    for (key, capture) in &all {
        let holds = capture.subjects.contains(&hex);
        assert_eq!(holds, capture.captured_at_ms <= first_run_end_ms, "{key}");
    }
    let bob = first.iter().find(|(_, c)| c.target.outcome.status == 500);
    let bob = &bob.unwrap().1;
    // A kept check of Bob's failure, and an open triage group that moves the
    // failures to triaged/.
    std::fs::create_dir_all(dir.join("reproit/kept")).unwrap();
    let kept = format!("reproit/kept/{}.json", bob.id);
    let bob_json = reproit_record::encode_capture(bob).unwrap();
    std::fs::write(dir.join(&kept), bob_json).unwrap();
    let identity = json(&reproit(dir, &["triage", "--json"]))[0]["identity"].clone();
    reproit(
        dir,
        &["triage", identity.as_str().unwrap(), "--priority", "high"],
    );

    let ids = |keep: &dyn Fn(&Capture) -> bool| -> Vec<String> {
        let all = stored(dir).into_iter().filter(|(_, c)| keep(c));
        all.map(|(key, _)| key).collect()
    };
    let mut expected = ids(&|c| c.captured_at_ms <= first_run_end_ms);
    assert!(
        expected.iter().any(|key| key.starts_with("triaged/")),
        "{expected:?}"
    );
    expected.push(kept.clone());
    expected.sort();
    let args = ["remove", "--subject", " Alice@Corp.io ", "--json"];
    let dry = json(&reproit(dir, &[&args[..], &["--dry-run"]].concat()));
    let removed = |report: &serde_json::Value| {
        let keys = report["removed"].as_array().unwrap().iter();
        let mut keys: Vec<String> = keys.map(|k| k.as_str().unwrap().to_owned()).collect();
        keys.sort();
        keys
    };
    assert_eq!(removed(&dry), expected);
    assert_eq!(stored(dir).len(), all.len(), "a dry run deletes nothing");
    assert!(dir.join(&kept).is_file());

    assert_eq!(removed(&json(&reproit(dir, &args))), expected);
    let left = stored(dir);
    assert_eq!(left.len(), all.len() + 1 - expected.len());
    assert!(
        left.iter()
            .all(|(_, c)| c.captured_at_ms > first_run_end_ms)
    );
    assert!(
        left.iter().any(|(_, c)| c.mask_key.is_none()),
        "dave's process"
    );
    assert!(!dir.join(&kept).exists());
    // No index object is left for a removed capture.
    let left_ids: Vec<String> = left.iter().map(|(_, c)| c.id.to_string()).collect();
    for entry in std::fs::read_dir(dir.join("sink/subjects")).unwrap() {
        for marker in std::fs::read_dir(entry.unwrap().path()).unwrap() {
            let name = marker.unwrap().file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json").unwrap();
            assert!(left_ids.iter().any(|left| left == id), "{name}");
        }
    }

    // The key is in no file that the app or the CLI wrote.
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(next).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                assert!(!text.contains(KEY), "the key is in {}", path.display());
            }
        }
    }
}

#[test]
fn remove_subject_needs_the_key() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("reproit.toml"),
        "[app]\nstart = \"x\"\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(["remove", "--subject", "alice@corp.io"])
        .current_dir(project.path())
        .env_remove("REPROIT_REDACT_KEY")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("REPROIT_REDACT_KEY"), "{stderr}");
}
