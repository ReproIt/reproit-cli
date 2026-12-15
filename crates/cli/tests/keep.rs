//! `keep --answer`, `keep --update`, `remove --kept-only`, and masked divergences, with the real
//! binary. The app is this test binary again: `reproit` starts it, and the `fake_app` test then
//! runs a small shim and an HTTP server that calls its dependencies through the replay proxy.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};

use reproit_cli::project::Project;
use reproit_record::{Body, Call, Capture, CaptureId, Effect, FORMAT, Reply, Ticks};
use serde_json::{Value, json};

/// The token that the app sends on every outbound call. No output may hold it.
const SECRET: &str = "sk_test_secret123";
/// The env var that holds the app's dependency paths. Unset, `fake_app` does nothing.
const CALLS_ENV: &str = "REPROIT_TEST_FAKE_CALLS";
/// Enough for the readiness probe and the replayed request.
const MAX_CONNECTIONS: usize = 32;

fn reproit(dir: &Path, calls: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .env(CALLS_ENV, calls)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// A project whose app is `fake_app`, with a failed capture of `GET /x` in the sink. The
/// capture holds one recorded call for each of `recorded`.
async fn project(dir: &Path, recorded: &[&str]) -> (Project, CaptureId) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let init = reproit(dir, "", &["init", "--", &exe, "--exact", "fake_app", "--nocapture"]);
    assert!(init.status.success(), "{init:?}");
    let ms = 1_797_166_490_000;
    let request = json!({"headers": [], "body": Body::default(), "method": "GET", "target": "/x"});
    let mut capture: Capture = serde_json::from_value(json!({"format": FORMAT,
        "id": CaptureId::new(ms, 1), "recorded_at_ms": ms, "op_id": "op", "request": request,
        "outcome": {"status": 500, "error": null}, "effects": [], "boot": [], "support": [],
        "ticks": Ticks::default(), "trace_id": "t-cascade"}))
    .unwrap();
    for path in recorded {
        let call = Call::Http {
            method: "GET".into(),
            url: format!("http://api.test{path}"),
            headers: vec![("authorization".into(), "Bearer tok_0123456789abcdef".into())],
            body: Body::default(),
        };
        let reply = Reply::Http { status: 200, headers: vec![], body: Body::default() };
        capture.effects.push(Effect::new(call, reply));
    }
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    (project, capture.id)
}

/// Replays `id` diverged with `--json`, checks that the output masks the secret, and returns
/// the call key to answer.
fn diverged_key(dir: &Path, calls: &str, id: &str) -> String {
    let human = reproit(dir, calls, &[id]);
    assert_eq!(human.status.code(), Some(3), "{human:?}");
    let out = reproit(dir, calls, &[id, "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    for shown in [text(&human), text(&out)] {
        assert!(!shown.contains(SECRET), "{shown}");
    }
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let call = &json["diverged"]["actual"]["call"]["http"];
    let auth = json!(["authorization", "Bearer [REDACTED]"]);
    assert!(call["headers"].as_array().unwrap().contains(&auth), "{json}");
    json["diverged"]["actual"]["key"].as_str().unwrap().to_owned()
}

fn answer_file(dir: &Path) -> String {
    let path = dir.join("answer.json");
    std::fs::write(&path, r#"{"status": 200, "body": {"ok": true}}"#).unwrap();
    path.display().to_string()
}

#[tokio::test]
async fn keep_with_answer_stores_it_so_check_needs_no_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, id) = project(dir, &["/charge"]).await;
    let id_text = id.to_string();
    // The fix adds an idempotency lookup that the capture does not hold.
    let fixed = format!("/charge,/idempotency?token={SECRET}");
    let key = diverged_key(dir, &fixed, &id_text);
    let human = text(&reproit(dir, &fixed, &[&id_text]));
    assert!(human.contains("/idempotency?token=[REDACTED]"), "{human}");
    let out = reproit(dir, &fixed, &["keep", &id_text]);
    assert!(text(&out).contains("not kept") && !project.check_path(&id).exists(), "{out:?}");

    let answer = answer_file(dir);
    let bad = reproit(dir, &fixed, &["keep", &id_text, "--answer", "http:get:nothex", &answer]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let out = reproit(dir, &fixed, &["keep", &id_text, "--answer", &key, &answer]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(text(&out).contains("kept .reproit/checks/"), "{out:?}");
    let kept = project.load_check(&id).unwrap();
    assert_eq!(kept.answers.keys().map(ToString::to_string).collect::<Vec<_>>(), [key]);

    let check = reproit(dir, &fixed, &["check"]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert!(text(&check).contains("PASS (1 checks)"), "{check:?}");
}

#[tokio::test]
async fn keep_update_answers_a_refactored_call_and_remove_kept_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, id) = project(dir, &["/orders?v=1"]).await;
    let id_text = id.to_string();
    let answer = answer_file(dir);
    let args = ["keep", "--update", &id_text, "--answer", "http:get:0123456789ab", &answer];
    let none = reproit(dir, "", &args);
    assert_eq!(none.status.code(), Some(2), "{none:?}");
    assert!(text(&none).contains("is not a kept check"), "{none:?}");
    assert_eq!(reproit(dir, "/orders?v=1", &["keep", &id_text]).status.code(), Some(0));

    // The refactored query is a call that the kept check does not hold.
    let refactored = format!("/orders?v=2&token={SECRET}");
    let check = reproit(dir, &refactored, &["check"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let json = reproit(dir, &refactored, &["check", "--json"]);
    for shown in [text(&check), text(&json)] {
        assert!(!shown.contains(SECRET), "{shown}");
    }
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let key = json["checks"][0]["diverged"]["actual"]["key"].as_str().unwrap().to_owned();

    let args = ["keep", "--update", &id_text, "--answer", &key, &answer];
    let out = reproit(dir, &refactored, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(text(&out).contains("updated .reproit/checks/"), "{out:?}");
    assert!(project.load_capture(&id).await.is_ok(), "the sink capture stays");
    assert_eq!(reproit(dir, &refactored, &["check"]).status.code(), Some(0));

    let out = reproit(dir, "", &["remove", &id_text, "--kept-only", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json, json!({"id": id_text, "removed_from_sink": false, "removed_check": true}));
    assert!(!project.check_path(&id).exists());
    assert!(project.load_capture(&id).await.is_ok(), "the sink capture stays");
    // Text output says where the capture is. With no kept check, nothing is deleted.
    project.write_check(&project.load_capture(&id).await.unwrap()).unwrap();
    let out = reproit(dir, "", &["remove", &id_text, "--kept-only"]);
    assert!(text(&out).contains("the capture stays in the sink"), "{out:?}");
    let out = reproit(dir, "", &["remove", &id_text, "--kept-only"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(project.load_capture(&id).await.is_ok(), "the sink capture stays");
}

#[tokio::test]
async fn app_that_dies_before_answering_is_an_error_not_a_verdict() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a"]).await.1.to_string();
    assert_eq!(reproit(dir, "/a", &["keep", &id]).status.code(), Some(0));
    // The app listens and then exits on the request. That is a config error, so it is not
    // `still_fails` (exit 1) but an error with the app's stderr (exit 2).
    for args in [&[id.as_str()][..], &["check"]] {
        let out = reproit(dir, "late_crash", args);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(text(&out).contains("app output:\n    KeyError: 'STRIPE_URL'"), "{out:?}");
        assert!(!text(&out).contains("still_fails"), "{out:?}");
    }
}

#[tokio::test]
async fn startup_crash_shows_its_reason_and_kept_traces_take_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a"]).await.1.to_string();
    assert_eq!(reproit(dir, "/a", &["keep", &id]).status.code(), Some(0));
    // The app exits before it listens. Replay and check name the reason from its stderr.
    for args in [&[id.as_str()][..], &["check"]] {
        let out = reproit(dir, "crash", args);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(text(&out).contains("app output:\n    KeyError: 'STRIPE_URL'"), "{out:?}");
    }
    let rename = |name: &str| text(&reproit(dir, "", &["rename", "t-cascade", name]));
    assert!(rename("cascade").contains("trace t-cascade is not kept"));
    std::fs::create_dir_all(dir.join(".reproit/checks/trace-t-cascade")).unwrap();
    assert!(rename("cascade").contains("renamed trace cascade (t-cascade)"));
    assert!(text(&reproit(dir, "", &["list"])).contains("  trace cascade (t-cascade)"));
    assert!(rename("").contains("unnamed trace t-cascade"));
    assert!(text(&reproit(dir, "", &["list"])).contains("  trace t-cascade"));
}

/// The app under replay. It runs only when `reproit` starts this binary with `CALLS_ENV` set.
#[test]
fn fake_app() {
    let Ok(calls) = std::env::var(CALLS_ENV) else { return };
    if calls == "crash" {
        eprintln!("KeyError: 'STRIPE_URL'");
        std::process::exit(1);
    }
    let var = |name: &str| std::env::var(name).unwrap();
    if calls == "late_crash" {
        // Listens, passes the readiness probe, then dies on the replayed request.
        let listener = TcpListener::bind(("127.0.0.1", var("PORT").parse::<u16>().unwrap()));
        let listener = listener.unwrap();
        let _probe = listener.accept().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&mut stream);
        eprintln!("KeyError: 'STRIPE_URL'");
        std::process::exit(1);
    }
    let mut control = Shim::connect(&var("REPROIT_CONTROL"));
    let proxy = var("HTTP_PROXY").trim_start_matches("http://").to_owned();
    let listener = TcpListener::bind(("127.0.0.1", var("PORT").parse::<u16>().unwrap())).unwrap();
    for stream in listener.incoming().take(MAX_CONNECTIONS) {
        let mut stream = stream.unwrap();
        let head = read_head(&mut stream);
        let op = head.lines().find_map(|l| l.strip_prefix("x-reproit-op: ")).map(str::to_owned);
        let Some(op) = op else { continue };
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        control.frame(&json!({"id": 2, "t": "start", "op": op, "req": req}));
        let ok = calls.split(',').all(|path| get(&proxy, path) == 200);
        let status = if ok { 200 } else { 500 };
        let error = (!ok).then(|| json!({"kind": "Error", "message": "a call failed"}));
        let outcome = json!({"status": status, "error": error});
        control.frame(&json!({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}}));
        let reply =
            format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        let _ = stream.write_all(reply.as_bytes());
    }
}

struct Shim(BufReader<TcpStream>);

impl Shim {
    fn connect(addr: &str) -> Self {
        let mut shim = Self(BufReader::new(TcpStream::connect(addr).unwrap()));
        shim.frame(&json!({"id": 1, "t": "hello", "sdk": "test", "version": "0"}));
        shim
    }

    fn frame(&mut self, frame: &Value) {
        writeln!(self.0.get_mut(), "{frame}").unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
    }
}

fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).to_ascii_lowercase()
}

/// `GET http://api.test<path>` through the proxy, with the secret token. Returns the status.
fn get(proxy: &str, path: &str) -> u16 {
    let mut stream = TcpStream::connect(proxy).unwrap();
    let request = format!(
        "GET http://api.test{path} HTTP/1.1\r\nhost: api.test\r\nauthorization: Bearer {SECRET}\r\n\
         connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    reply.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
}
