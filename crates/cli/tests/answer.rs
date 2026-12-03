//! `check` and `port --answer` against a real app (decision 178). The app
//! records a failure, then its fix makes an http call that the capture does
//! not hold. Without an answer the check is `diverged` and fails. With the
//! answer that the printed command names, the check is `fixed` and lists the
//! answered call. The test binary is also the app: `app` is an ignored test
//! that runs only when `REPROIT_MODE` is set, because replay passes no other
//! variable.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use reproit_record::{Capture, Label, decode_capture};
use serde_json::{Value, json};

const DEADLINE: Duration = Duration::from_secs(30);

/// Fails before the fix. The fix charges the card first, a call that the
/// capture never recorded. The fix is a file, so replay of the same binary
/// runs the new code.
async fn order() -> (StatusCode, &'static str) {
    let _ = reproit::env::var("SHOP_NAME");
    if !Path::new("fixed").exists() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "no payment");
    }
    let charge = reproit::http::Client::new()
        .post("http://payments.test/charge")
        .json(&json!({"cents": 500}))
        .send()
        .await;
    match charge {
        Ok(response) if response.status().is_success() => (StatusCode::OK, "paid"),
        _ => (StatusCode::BAD_GATEWAY, "payment failed"),
    }
}

#[test]
#[ignore = "the app process of the answer tests"]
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
            .route("/orders", post(order))
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("ANSWER_PORT").map_or(0, |port| port.parse().unwrap());
        reproit::serve(("127.0.0.1", port), router).await.unwrap();
    });
}

/// A key pair made at run time, so no private key is committed.
static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn send_order(port: u16) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = "POST /orders HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\
                           connection: close\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
            let _ = stream.read_to_string(&mut String::new());
            return;
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn captures(dir: &Path) -> Vec<Capture> {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let entries = std::fs::read_dir(dir.join(".reproit/captures")).into_iter();
    let paths = entries.flatten().map(|entry| entry.unwrap().path());
    let json = paths.filter(|path| path.extension().is_some_and(|ext| ext == "json"));
    let open = |path| decode_capture(&opener.open(&std::fs::read(path).unwrap()).unwrap());
    json.map(|path| open(path).unwrap()).collect()
}

/// A project whose app is this test binary, and the ID of its recorded
/// failure.
fn recorded_failure() -> (tempfile::TempDir, String) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    let config = format!(
        "[app]\nstart = \"{} --ignored --exact app --nocapture\"\n\n[sink]\npublic_key = \"{}\"\n",
        exe.display(),
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let port = free_port();
    let mut app = Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("ANSWER_PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    send_order(port);
    let deadline = Instant::now() + DEADLINE;
    let failure = loop {
        let found = captures(dir)
            .into_iter()
            .find(|c| c.label == Label::Failure);
        if let Some(capture) = found {
            break capture;
        }
        assert!(Instant::now() < deadline, "no failure capture");
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = app.kill();
    let _ = app.wait();
    (project, failure.id.to_string())
}

fn reproit(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env("REPROIT_PRIVATE_KEY", &SEAL.1)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    let (out, err) = (&output.stdout, &output.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(out),
        String::from_utf8_lossy(err)
    )
}

fn write(dir: &Path, name: &str, value: &Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, value.to_string()).unwrap();
    path.display().to_string()
}

#[test]
fn an_unrecorded_call_fails_check_until_it_is_answered() {
    let (project, id) = recorded_failure();
    let dir = project.path();
    std::fs::write(dir.join("fixed"), "").unwrap();

    // No answer: `diverged`, and check fails although `[check] block` has
    // its default list, which does not name `diverged`.
    let check = reproit(dir, &["check", &id, "--no-sandbox"]);
    let shown = text(&check);
    assert_eq!(check.status.code(), Some(1), "{shown}");
    assert!(shown.contains("FAIL diverged"), "{shown}");
    let json = reproit(dir, &["check", &id, "--no-sandbox", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    let stop = &result[0]["stopped_at"];
    assert_eq!(stop["kind"], "http");
    assert_eq!(stop["target"], "POST http://payments.test/charge");
    let call_key = stop["call_key"].as_str().unwrap().to_owned();
    // The exact command, with only the file left to the developer.
    let command = format!("reproit port {id} --no-sandbox --answer {call_key} <file>");
    assert_eq!(stop["command"], command.as_str());
    assert!(
        shown.contains(&format!("answer it: {command}\n")),
        "{shown}"
    );
    assert!(
        shown.contains(&format!("call_key: {call_key}\n")),
        "{shown}"
    );

    // A wrong kind is refused, and nothing is kept.
    let env_shaped = write(dir, "env.json", &json!({"ok": {"value": "paid"}}));
    let port = ["port", &id, "--no-sandbox", "--answer", &call_key];
    let refused = reproit(dir, &[&port[..], &[&env_shaped]].concat());
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        text(&refused).contains("an http answer must be"),
        "{}",
        text(&refused)
    );
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());

    // The printed command with the file filled in gives `fixed`.
    let paid = json!({"ok": {"status": 200, "headers": [],
        "body": {"encoding": "json", "value": {"paid": true}}}});
    let answer = write(dir, "paid.json", &paid);
    let ported = reproit(dir, &[&port[..], &[&answer]].concat());
    let shown = text(&ported);
    assert!(ported.status.success(), "{shown}");
    let note = "fixed (1 answered call: POST payments.test/charge)";
    assert!(shown.contains(note), "{shown}");
    let check = reproit(dir, &["check", "--no-sandbox"]);
    let shown = text(&check);
    assert_eq!(check.status.code(), Some(0), "{shown}");
    assert!(shown.contains(&format!("ok   {note}")), "{shown}");

    // The kept check holds the answer as a marked effect with that call key.
    let kept = std::fs::read(dir.join(format!("reproit/kept/{id}.json"))).unwrap();
    let kept = decode_capture(&kept).unwrap();
    let answered: Vec<_> = (kept.target.effects.iter())
        .filter(|e| e.answered)
        .collect();
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].call_key, call_key);
}

#[test]
fn an_answer_never_replaces_a_recorded_call() {
    let (project, id) = recorded_failure();
    let dir = project.path();
    let capture = captures(dir).into_iter().find(|c| c.id.as_str() == id);
    let capture = capture.unwrap();
    let recorded = capture
        .target
        .effects
        .iter()
        .find(|e| e.kind().as_str() == "env");
    let call_key = recorded.unwrap().call_key.clone();
    let answer = write(dir, "env.json", &json!({"ok": {"value": "other shop"}}));
    let refused = reproit(
        dir,
        &["port", &id, "--no-sandbox", "--answer", &call_key, &answer],
    );
    let shown = text(&refused);
    assert_eq!(refused.status.code(), Some(2), "{shown}");
    assert!(
        shown.contains("already has a recording of this call"),
        "{shown}"
    );
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());
}
