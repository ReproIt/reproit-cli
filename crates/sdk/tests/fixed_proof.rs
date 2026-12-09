//! Trial 22 (decision 252): a handler logged `tracing::error!` and answered
//! 200 when the customer name was `log-bug`. The capture holds the name as a
//! mask, so replay took the other path, where the app called a webhook. Two
//! answers for those calls gave `fixed`, and `keep` and `check` passed with
//! the bug still in the code. Now a failure gives `fixed` only after a replay
//! of the same capture gave `still_fails`.
//!
//! Each failure kind (a 500, a panic, an error log) is tested the same way:
//! an unrelated change makes replay stop at a call, the answer to it still
//! gives `still_fails`, and only the real fix gives `fixed`. The test binary
//! is also the app: `app` is an ignored test that runs only when
//! `REPROIT_MODE` is set. A file in the project folder is a code change,
//! because replay passes no other variable. The CLI binary must be built
//! (`cargo build -p reproit-cli`).
//!
//! Trial 24 (decision 269): a handler logged an error and answered 200, and
//! the right fix answers 503. `keep --expect-failure` pins the 503.
//!
//! Decision 260: the fix also adds a route, an instance ID, and a startup
//! line that reads the clock, so the startup makes new clock and random
//! reads, and the fix is still `fixed`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use reproit_record::{Capture, Label, decode_capture};
use serde_json::{Value, json};

mod common;

const DEADLINE: Duration = Duration::from_secs(30);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";
/// A closed port: the recorded call gets an error at once.
const WEBHOOK: &str = "http://127.0.0.1:9/notify";

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// The planted bug of trial 22: the bug path makes no call, the other path
/// calls the webhook.
async fn customers(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    if body["name"] == "log-bug" {
        tracing::error!("notification dispatch failed, returning success anyway");
        return (StatusCode::OK, Json(json!({"ok": true})));
    }
    let _ = reproit::http::Client::new()
        .post(WEBHOOK)
        .body("1")
        .send()
        .await;
    (StatusCode::OK, Json(json!({"id": 1})))
}

/// Calls the webhook, then fails as `kind` says. The file `v2` changes the
/// call and not the bug. The file `fixed` is the fix. Each kind sends its
/// own body, so a call of the prefix never has the key of the target's call.
/// A body with no space stays raw, so replay sees the change.
async fn fails(kind: &str) -> (StatusCode, &'static str) {
    let version = if Path::new("v2").exists() { "v2" } else { "v1" };
    let body = format!("{kind}-{version}");
    let _ = reproit::http::Client::new()
        .post(WEBHOOK)
        .body(body)
        .send()
        .await;
    if Path::new("fixed").exists() {
        return (StatusCode::OK, "sent");
    }
    match kind {
        "status" => (StatusCode::INTERNAL_SERVER_ERROR, "not sent"),
        "panic" => panic!("dispatch failed"),
        _ => {
            tracing::error!("notification dispatch failed");
            (StatusCode::OK, "sent")
        }
    }
}

/// Trial 24: logs an error and answers 200. The fix in `unavailable`
/// answers 503 and logs nothing.
async fn wrong() -> (StatusCode, &'static str) {
    if Path::new("unavailable").exists() {
        return (StatusCode::SERVICE_UNAVAILABLE, "try again");
    }
    tracing::error!("payment provider down, answering success anyway");
    (StatusCode::OK, "paid")
}

/// Trial 30c: a query bug answers 404 for a customer that exists. The fix
/// in `found` answers 200.
async fn lookup() -> StatusCode {
    if Path::new("found").exists() {
        return StatusCode::OK;
    }
    StatusCode::NOT_FOUND
}

/// Trial 33 (decision 305): a dependency is down. The bug answers 200 with an
/// error log. The fix in `bounded` answers 503 and keeps the log on purpose.
async fn degraded() -> StatusCode {
    tracing::error!("upstream unavailable");
    if Path::new("bounded").exists() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::OK
}

/// Trial 33: a write answers 201 and logs that its welcome email failed.
/// The team states that both are correct.
async fn welcome() -> StatusCode {
    tracing::error!("customer welcome email failed");
    StatusCode::CREATED
}

#[test]
#[ignore = "the app process of the fixed proof tests"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    {
        use tracing_subscriber::prelude::*;
        tracing_subscriber::registry()
            .with(reproit::log::Layer)
            .init();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    tracing::info!(at = ?reproit::time::now(), "starting");
    runtime.block_on(async {
        let mut router = Router::new()
            .route("/customers", post(customers))
            .route("/status", post(|| fails("status")))
            .route("/panic", post(|| fails("panic")))
            .route("/logged", post(|| fails("logged")))
            .route("/wrong", post(wrong))
            .route("/lookup", post(lookup))
            .route("/degraded", post(degraded))
            .route("/welcome", post(welcome))
            .layer(tower_http::catch_panic::CatchPanicLayer::new())
            .layer(reproit::Layer::new());
        if Path::new("fixed").exists() {
            let id = reproit::uuid::new_v4();
            tracing::info!(%id, at = ?reproit::time::now(), "version route added");
            router = router.route("/version", get(|| async { "2" }));
        }
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

fn cli() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = format!("reproit{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|cli| cli.is_file());
    found.expect("build the CLI first: cargo build -p reproit-cli")
}

fn send_post(port: u16, path: &str, body: &str) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let length = body.len();
            let request = format!(
                "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
                 content-length: {length}\r\nconnection: close\r\n\r\n{body}"
            );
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

/// A project whose app is this test binary, and the failure ID of each POST
/// of `(path, body)`, in order.
fn recorded(posts: &[(&str, &str)]) -> (tempfile::TempDir, Vec<String>) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{}\"\n\n[sink]\npublic_key = \"{}\"\n",
        start.replace('\\', "\\\\"),
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let mut app = Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let port = common::app_port(dir, &mut app);
    for (path, body) in posts {
        send_post(port, path, body);
    }
    let deadline = Instant::now() + DEADLINE;
    let ids = loop {
        // A failure, or for a route with no failure (trial 30c) a success.
        let all = captures(dir);
        let failure = |c: &&Capture| c.label == Label::Failure;
        let failures: Vec<&Capture> = all.iter().filter(failure).chain(&all).collect();
        let id = |(path, _): &(&str, &str)| {
            let route = format!("POST {path}");
            let found = failures.iter().find(|c| c.target.name == route);
            found.map(|capture| capture.id.to_string())
        };
        if let Some(ids) = posts.iter().map(id).collect::<Option<Vec<_>>>() {
            break ids;
        }
        assert!(Instant::now() < deadline, "no failure capture");
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = app.kill();
    let _ = app.wait();
    (project, ids)
}

fn reproit(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(cli());
    command.args(args).arg("--no-sandbox").current_dir(dir);
    command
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

/// The `reproit <id> --json` report of `id` with `args`.
fn replay(dir: &Path, id: &str, args: &[&str]) -> Value {
    let output = reproit(dir, &[&["--json", id][..], args].concat());
    assert!(output.status.success(), "{}", text(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The `--answer` flags for each call where `reproit <id>` of `id` stopped, with an
/// http answer of 200. A prefix operation can stop replay first, so this
/// answers until replay runs through, at most `MAX_ANSWERS` times.
fn answer(dir: &Path, id: &str) -> Vec<String> {
    const MAX_ANSWERS: usize = 4;
    let mut answers: Vec<String> = Vec::new();
    for _ in 0..MAX_ANSWERS {
        let flags: Vec<&str> = answers.iter().map(String::as_str).collect();
        let report = replay(dir, id, &flags);
        if report["verdict"] != "diverged" {
            assert!(!answers.is_empty(), "replay did not stop: {report}");
            return answers;
        }
        let call_key = report["stopped_at"]["call_key"]
            .as_str()
            .unwrap()
            .to_owned();
        let file = dir.join(format!("{}.json", &call_key[7..19]));
        let ok = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
        std::fs::write(&file, ok.to_string()).unwrap();
        answers.extend(["--answer".into(), call_key, file.display().to_string()]);
    }
    panic!("replay of {id} still stops after {MAX_ANSWERS} answers");
}

/// Trial 22: the unchanged app with answers is not `fixed`, so `keep`
/// refuses it and nothing reaches `check`.
#[test]
fn an_answered_path_that_production_never_took_is_not_fixed() {
    let body = r#"{"name":"log-bug","email":"a@example.test","address":"1 Error Road"}"#;
    let (project, ids) = recorded(&[("/customers", body)]);
    let (dir, id) = (project.path(), ids[0].as_str());
    let capture = captures(dir).into_iter().find(|c| c.id.as_str() == id);
    let error = capture.unwrap().target.outcome.error.unwrap();
    assert_eq!(error.error_type, "error_log");
    let answers = answer(dir, id);
    let flags: Vec<&str> = answers.iter().map(String::as_str).collect();
    let report = replay(dir, id, &flags);
    assert_eq!(report["verdict"], "incomplete", "{report}");
    let detail = report["detail"].as_str().unwrap();
    assert!(detail.contains("never gave still_fails"), "{detail}");
    let kept = reproit(dir, &[&["keep", id][..], &flags].concat());
    assert_eq!(kept.status.code(), Some(2), "{}", text(&kept));
    assert!(
        text(&kept).contains("not ported: replay gives incomplete"),
        "{}",
        text(&kept)
    );
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());
    let checked = reproit(dir, &["check", id]);
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked));
}

/// A fix made before any replay of the bug is not proven yet. Replay of the
/// bug gives the proof, and then the same fix is `fixed`.
#[test]
fn a_fix_needs_a_replay_that_still_failed_first() {
    let (project, ids) = recorded(&[("/status", "{}")]);
    let (dir, id) = (project.path(), ids[0].as_str());
    std::fs::write(dir.join("fixed"), "").unwrap();
    assert_eq!(replay(dir, id, &[])["verdict"], "incomplete");
    std::fs::remove_file(dir.join("fixed")).unwrap();
    assert_eq!(replay(dir, id, &[])["verdict"], "still_fails");
    std::fs::write(dir.join("fixed"), "").unwrap();
    let report = replay(dir, id, &[]);
    assert_eq!(report["verdict"], "fixed", "{report}");
    let detail = report["detail"].as_str().unwrap();
    let note = "new startup clock or random reads: 2";
    assert!(detail.contains(note), "{detail}");
}

/// Trial 24 (decision 269): the right fix of a wrong 200 with an error log
/// answers 503, which is `different_failure`. `keep --expect-failure` refuses
/// it until the code with the bug gave `still_fails`. Then `reproit <id>` names the
/// flag, the check is kept and passes, and the revert fails it.
#[test]
fn an_error_log_fixed_to_a_503_is_kept_as_an_expected_failure() {
    let (project, ids) = recorded(&[("/wrong", "{}")]);
    let (dir, id) = (project.path(), ids[0].as_str());
    let pin = || reproit(dir, &["keep", id, "--expect-failure"]);
    let fixed = dir.join("unavailable");
    std::fs::write(&fixed, "").unwrap();
    let report = replay(dir, id, &[]);
    assert_eq!(report["verdict"], "different_failure", "{report}");
    assert_eq!(report["hint"], Value::Null, "{report}");
    let refused = pin();
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    let rule = "--expect-failure keeps only a different_failure response";
    assert!(text(&refused).contains(rule), "{}", text(&refused));
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());
    std::fs::remove_file(&fixed).unwrap();
    assert_eq!(replay(dir, id, &[])["verdict"], "still_fails");
    std::fs::write(&fixed, "").unwrap();
    let report = replay(dir, id, &[]);
    assert_eq!(report["verdict"], "different_failure", "{report}");
    let hint = format!("reproit keep {id} --no-sandbox --expect-failure");
    assert_eq!(report["hint"], hint.as_str(), "{report}");
    let kept = pin();
    assert!(kept.status.success(), "{}", text(&kept));
    let pinned = "fixed (expected failure: status 503, recorded)";
    assert!(text(&kept).contains(pinned), "{}", text(&kept));
    let checked = reproit(dir, &["--json", "check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    let results: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(results[0]["verdict"], "fixed", "{results}");
    assert_eq!(results[0]["expected"], "failure: status 503", "{results}");
    std::fs::remove_file(&fixed).unwrap();
    let checked = reproit(dir, &["check"]);
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked));
    assert!(
        text(&checked).contains("FAIL still_fails"),
        "{}",
        text(&checked)
    );
}

/// Trial 30c (decision 281): a wrong 404 was a success, so `keep` held it as
/// `same`. With `keep --expect 200` the 404 is the bug: the check fails until
/// the fix gives 200.
#[test]
fn a_wrong_404_kept_with_an_expected_status_fails_until_the_fix() {
    let (project, ids) = recorded(&[("/lookup", "{}")]);
    let (dir, id) = (project.path(), ids[0].as_str());
    let refused = reproit(dir, &["keep", id, "--expect", "600"]);
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    let kept = reproit(dir, &["keep", id, "--expect", "200"]);
    assert!(kept.status.success(), "{}", text(&kept));
    let still = "still_fails (expected status 200, recorded)";
    assert!(text(&kept).contains(still), "{}", text(&kept));
    let checked = reproit(dir, &["check"]);
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked));
    std::fs::write(dir.join("found"), "").unwrap();
    let checked = reproit(dir, &["--json", "check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    let results: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(results[0]["verdict"], "fixed", "{results}");
    assert_eq!(results[0]["expected"], "status 200", "{results}");
}

/// Trial 33 (decision 305): the fix of a wrong 200 answers 503 and keeps its
/// error log. `reproit <id>` gives `still_fails` and names `keep --expect 503`. The
/// kept check passes with the log, and the revert to 200 fails it.
#[test]
fn a_503_that_keeps_its_error_log_is_kept_with_expect_and_passes() {
    let (project, ids) = recorded(&[("/degraded", "{}")]);
    let (dir, id) = (project.path(), ids[0].as_str());
    assert_eq!(replay(dir, id, &[])["verdict"], "still_fails");
    let bounded = dir.join("bounded");
    std::fs::write(&bounded, "").unwrap();
    let report = replay(dir, id, &[]);
    assert_eq!(report["verdict"], "still_fails", "{report}");
    let hint = format!("reproit keep {id} --no-sandbox --expect 503");
    assert_eq!(report["hint"], hint.as_str(), "{report}");
    let out = text(&reproit(dir, &[id]));
    let next = "the status is now 503 and the error log stayed. If both are now correct";
    assert!(out.contains(&format!("{next}: {hint}")), "{out}");
    let refused = reproit(dir, &["keep", id, "--expect-failure"]);
    assert!(text(&refused).contains(&hint), "{}", text(&refused));
    let kept = reproit(dir, &["keep", id, "--expect", "503"]);
    assert!(kept.status.success(), "{}", text(&kept));
    let checked = reproit(dir, &["--json", "check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    let results: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(results[0]["verdict"], "fixed", "{results}");
    assert_eq!(
        results[0]["expected"], "failure: status 503: error_log",
        "{results}"
    );
    std::fs::remove_file(&bounded).unwrap();
    let checked = reproit(dir, &["check"]);
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked));
    assert!(
        text(&checked).contains("FAIL still_fails"),
        "{}",
        text(&checked)
    );
}

/// Trial 33 (decision 305): a 201 with an error log that the team states is
/// correct is kept with `--expect 201` as `same`, and `check` passes.
#[test]
fn a_201_with_an_error_log_kept_as_correct_passes() {
    let (project, ids) = recorded(&[("/welcome", "{}")]);
    let (dir, id) = (project.path(), ids[0].as_str());
    let kept = reproit(dir, &["keep", id, "--expect", "201"]);
    assert!(kept.status.success(), "{}", text(&kept));
    assert!(
        text(&kept).contains("same (expected failure: status 201"),
        "{}",
        text(&kept)
    );
    let checked = reproit(dir, &["--json", "check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    let results: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(results[0]["verdict"], "same", "{results}");
}

/// For each failure kind: an unrelated change with an answer still fails,
/// and the fix with the same answer is `fixed`, kept, and checked.
#[test]
fn every_failure_kind_still_fails_with_answers_until_it_is_fixed() {
    let posts = [("/status", "{}"), ("/panic", "{}"), ("/logged", "{}")];
    let (project, ids) = recorded(&posts);
    let dir = project.path();
    for id in &ids {
        assert_eq!(replay(dir, id, &[])["verdict"], "still_fails", "{id}");
    }
    std::fs::write(dir.join("v2"), "").unwrap();
    let answered: Vec<Vec<String>> = ids.iter().map(|id| answer(dir, id)).collect();
    for (id, answers) in ids.iter().zip(&answered) {
        let flags: Vec<&str> = answers.iter().map(String::as_str).collect();
        let report = replay(dir, id, &flags);
        assert_eq!(report["verdict"], "still_fails", "{id}: {report}");
        assert!(
            !report["answered"].as_array().unwrap().is_empty(),
            "{report}"
        );
    }
    std::fs::write(dir.join("fixed"), "").unwrap();
    for (id, answers) in ids.iter().zip(&answered) {
        let flags: Vec<&str> = answers.iter().map(String::as_str).collect();
        assert_eq!(replay(dir, id, &flags)["verdict"], "fixed", "{id}");
        let kept = reproit(dir, &[&["keep", id][..], &flags].concat());
        assert!(kept.status.success(), "{}", text(&kept));
    }
    let checked = reproit(dir, &["check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    assert!(
        text(&checked).contains("3 checked, 0 failed"),
        "{}",
        text(&checked)
    );
}
