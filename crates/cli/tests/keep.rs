//! `keep --answer`, `keep --update`, `remove --kept-only`, and masked divergences, with the real
//! binary. The app is this test binary again: `reproit` starts it, and the `fake_app` test then
//! runs a small shim and an HTTP server that calls its dependencies through the replay proxy.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Output;

use reproit_cli::project::Project;
use reproit_record::{Body, Call, CaptureId, Effect, Reply};
use serde_json::{Value, json};

mod common;
use common::{edit_config, fake_cloud, read_head, text};

/// The token that the app sends on every outbound call. No output may hold it.
const SECRET: &str = "sk_test_secret123";
/// The env var that holds the app's dependency paths. Unset, `fake_app` does nothing.
const CALLS_ENV: &str = "REPROIT_TEST_FAKE_CALLS";
/// Enough for the readiness probe and the replayed request.
const MAX_CONNECTIONS: usize = 32;

fn reproit(dir: &Path, calls: &str, args: &[&str]) -> Output {
    common::reproit(dir, &[(CALLS_ENV, calls)], args)
}

/// A project whose app is `fake_app`, with a failed capture of `GET /x` in the sink. The
/// capture holds one recorded call for each of `recorded`.
async fn project(dir: &Path, recorded: &[&str]) -> (Project, CaptureId) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let init = reproit(
        dir,
        "",
        &["init", "--", &exe, "--exact", "fake_app", "--nocapture", "--", "--port", "8000"],
    );
    assert!(init.status.success(), "{init:?}");
    let mut capture = common::failed_capture(1_797_166_490_000, Some("t-cascade"));
    for path in recorded {
        let call = Call::Http {
            method: "GET".into(),
            url: format!("http://api.test{path}"),
            headers: vec![("authorization".into(), "Bearer tok_0123456789abcdef".into())],
            body: Body::default(),
        };
        let reply =
            Reply::Http { status: 200, headers: vec![], body: Body::default(), trailers: vec![] };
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
async fn app_that_dies_is_an_error_with_its_reason_and_kept_traces_take_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a"]).await.1.to_string();
    assert_eq!(reproit(dir, "/a", &["keep", &id]).status.code(), Some(0));
    // The app exits before it listens (`crash`), or listens and exits on the request. Either is
    // a config error, so not `still_fails` (exit 1) but an error with the app's stderr (exit 2).
    for calls in ["crash", "late_crash"] {
        for args in [&[id.as_str()][..], &["check"]] {
            let out = reproit(dir, calls, args);
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            assert!(text(&out).contains("app output:\n    KeyError: 'STRIPE_URL'"), "{out:?}");
            assert!(!text(&out).contains("still_fails"), "{out:?}");
        }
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
    if calls == "addr_once" {
        let seen = Path::new(".reproit/addr_once.seen");
        if !seen.exists() {
            std::fs::write(seen, b"1").unwrap();
            eprintln!("Address already in use (os error 48)");
            std::process::exit(1);
        }
        common::serve(MAX_CONNECTIONS, |_| (200, Some(json!({"status": 200})), String::new()));
        return;
    }
    if calls == "no_listen" {
        std::thread::sleep(std::time::Duration::from_secs(30));
        return;
    }
    if calls == "boot_miss" {
        // As an EF migration at startup: a call that the capture lacks fails, so the app aborts
        // before it listens.
        let proxy = std::env::var("HTTP_PROXY").unwrap();
        let proxy = proxy.trim_start_matches("http://");
        if get(proxy, "/unrecorded") != 200 {
            eprintln!("migration failed");
            std::process::exit(134);
        }
    }
    if calls == "late_miss" {
        // As an unhandled rejection after the request: the answer-less call kills the app.
        let listener = TcpListener::bind(("127.0.0.1", common::app_port())).unwrap();
        let _probe = listener.accept().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&mut stream);
        let proxy = std::env::var("HTTP_PROXY").unwrap();
        if get(proxy.trim_start_matches("http://"), "/unrecorded") != 200 {
            std::process::exit(1);
        }
    }
    let var = |name: &str| std::env::var(name).unwrap();
    let in_service_a = std::env::current_dir().unwrap().ends_with("a");
    if calls == "late_crash" || (calls == "worker" && in_service_a) {
        // Listens, passes the readiness probe, then dies on the replayed request.
        let listener = TcpListener::bind(("127.0.0.1", common::app_port())).unwrap();
        let _probe = listener.accept().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&mut stream);
        eprintln!("KeyError: 'STRIPE_URL'");
        std::process::exit(1);
    }
    #[cfg(unix)]
    if calls == "worker" {
        // A worker in the app's process group, as a web server's worker processes are.
        let null = std::process::Stdio::null;
        let mut worker = std::process::Command::new("sleep");
        #[expect(clippy::zombie_processes, reason = "only a kill of the app's group ends it")]
        let worker = worker.arg("60").stdin(null()).stdout(null()).stderr(null()).spawn().unwrap();
        std::fs::write("worker.pid", worker.id().to_string()).unwrap();
        common::serve(MAX_CONNECTIONS, |_| (200, Some(json!({"status": 200})), String::new()));
        return;
    }
    let proxy = var("HTTP_PROXY").trim_start_matches("http://").to_owned();
    common::serve(MAX_CONNECTIONS, |_| {
        let ok = calls.split(',').all(|path| get(&proxy, path) == 200);
        let status = if ok { 200 } else { 500 };
        let error = (!ok).then(|| json!({"kind": "Error", "message": "a call failed"}));
        (status, Some(json!({"status": status, "error": error})), String::new())
    });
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

#[tokio::test]
async fn replay_retries_when_chosen_port_is_taken_before_app_binds() {
    let ports = reproit_cli::app_ports::lease_ports(4).unwrap();
    let unique: std::collections::BTreeSet<u16> =
        ports.iter().map(reproit_cli::app_ports::AppPort::number).collect();
    assert_eq!(unique.len(), 4);
    let tmp = tempfile::tempdir().unwrap();
    let (_, id) = project(tmp.path(), &[]).await;
    let out = reproit(tmp.path(), "addr_once", &[&id.to_string()]);
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out).contains("fixed"), "{}", text(&out));
}

/// A trace whose first service fails must still stop every other service with its workers. An
/// early return on that error leaves the workers of later services running.
/// Windows has no process groups, so this runs on Unix only.
#[cfg(unix)]
#[tokio::test]
async fn failed_trace_stops_the_workers_of_every_service() {
    use std::process::Command;
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for name in ["a", "b"] {
        std::fs::create_dir(dir.join(name)).unwrap();
        project(&dir.join(name), &[]).await;
    }
    let out =
        reproit(dir, "worker", &["trace", "t-cascade", "--service", "a=a", "--service", "b=b"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(text(&out).contains("KeyError: 'STRIPE_URL'"), "{out:?}");
    let pid = std::fs::read_to_string(dir.join("b/worker.pid")).unwrap();
    let alive = || Command::new("kill").args(["-0", &pid]).output().unwrap().status.success();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let leaked = alive();
    let _ = Command::new("kill").args(["-9", &pid]).output();
    assert!(!leaked, "the worker of service b outlived reproit trace: {}", text(&out));
}

/// A divergence that ends the app, before it listens or after it answered, still gives
/// `diverged` with its call key, because the proxy saw the call.
#[tokio::test]
async fn divergence_that_kills_the_app_keeps_its_call_key() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &[]).await.1.to_string();
    for calls in ["boot_miss", "late_miss"] {
        let human = reproit(dir, calls, &[&id]);
        assert_eq!(human.status.code(), Some(3), "{calls}: {}", text(&human));
        let shown = text(&human);
        assert!(shown.contains("diverged") && shown.contains("--answer http:get:"), "{shown}");
        let out = reproit(dir, calls, &[&id, "--json"]);
        assert_eq!(out.status.code(), Some(3), "{calls}: {}", text(&out));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["result"], "diverged", "{json}");
        let key = json["diverged"]["actual"]["key"].as_str().unwrap();
        assert!(key.starts_with("http:get:"), "{json}");
        assert!(json["diverged"]["answer"].as_str().unwrap().contains(key), "{json}");
        let template = format!("reproit {id} --answer '{key}={HTTP_TEMPLATE}'");
        assert_eq!(json["diverged"]["answer_template"], template, "{json}");
        assert!(shown.contains(&format!("\n  answer: {template}")), "{shown}");
        let report = reproit(dir, calls, &["bugreport"]);
        let report: Value = serde_json::from_slice(&report.stdout).unwrap();
        let want = json!({"capture_id": id, "verdict": "diverged", "diverged_at_call": null,
            "startup": json["diverged"]["startup"], "same_sql_different_params": false});
        assert_eq!(report["replay_verdict"], want, "{calls}");
    }
}

const HTTP_TEMPLATE: &str =
    r#"{"status":200,"headers":{"content-type":"application/json"},"body":{}}"#;

/// The printed template is pasteable: `keep` takes it as it is, and `--answers` and the
/// two-argument inline form give the same kept check.
#[tokio::test]
async fn printed_template_and_inline_forms_keep_the_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, id) = project(dir, &["/charge"]).await;
    let id_text = id.to_string();
    let fixed = "/charge,/idempotency";
    let out = reproit(dir, fixed, &[&id_text, "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let key = json["diverged"]["actual"]["key"].as_str().unwrap().to_owned();
    let pasted = format!("{key}={HTTP_TEMPLATE}");
    let map = dir.join("map.json");
    std::fs::write(&map, json!({ &key: {"status": 200} }).to_string()).unwrap();
    let map = map.display().to_string();
    let forms: [Vec<&str>; 3] = [
        vec!["--answer", &pasted],
        vec!["--answer", &key, r#"{"status": 200}"#],
        vec!["--answers", &map],
    ];
    for form in forms {
        let args = [&["keep", id_text.as_str()][..], &form].concat();
        let out = reproit(dir, fixed, &args);
        assert_eq!(out.status.code(), Some(0), "{form:?}: {out:?}");
        let kept = project.load_check(&id).unwrap();
        assert_eq!(kept.answers.len(), 1, "{form:?}");
        std::fs::remove_file(project.check_path(&id)).unwrap();
    }
}

/// An app that skips some recorded calls on purpose still uses others, so it is still `fixed`.
#[tokio::test]
async fn fix_that_skips_one_recorded_call_is_still_fixed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a", "/b"]).await.1.to_string();
    let out = reproit(dir, "/a", &[&id, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("\"result\":\"fixed\""), "{}", text(&out));
}

/// `keep --update` warns about an answer key that no call asks for, so a typo does not pass.
#[tokio::test]
async fn keep_update_warns_about_an_answer_that_no_call_used() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/orders"]).await.1.to_string();
    assert_eq!(reproit(dir, "/orders", &["keep", &id]).status.code(), Some(0));
    let answer = answer_file(dir);
    let stale = "http:get:0123456789ab";
    let args = ["keep", "--update", &id, "--answer", stale, &answer];
    let out = reproit(dir, "/orders", &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("warning") && err.contains(stale) && err.contains("never used"), "{err}");
}

/// The sink capture of a kept check is often gone (CI, another machine), so the printed command
/// must load the kept check. This runs that command.
#[cfg(unix)]
#[tokio::test]
async fn the_command_for_a_diverged_kept_check_works_without_the_sink() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a"]).await.1.to_string();
    assert_eq!(reproit(dir, "/a", &["keep", &id]).status.code(), Some(0));
    std::fs::remove_dir_all(dir.join(".reproit/captures")).unwrap();
    let check = reproit(dir, "/a,/new", &["check"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let shown = text(&check);
    assert!(shown.contains("made a call that production did not make (changed SQL"), "{shown}");
    let command = shown.lines().find_map(|l| l.strip_prefix("  answer: ")).expect(&shown);
    let bin = Path::new(env!("CARGO_BIN_EXE_reproit")).parent().unwrap().display();
    let path = format!("{bin}:{}", std::env::var("PATH").unwrap());
    let out = std::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs([("PATH", path.as_str()), (CALLS_ENV, "/a,/new")])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{command}: {}", text(&out));
    assert_eq!(reproit(dir, "/a,/new", &["check"]).status.code(), Some(0));
}

#[tokio::test]
async fn a_refused_check_report_fails_the_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &["/a"]).await.1.to_string();
    assert_eq!(reproit(dir, "/a", &["keep", &id]).status.code(), Some(0));
    let git = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    for args in [&["init", "-q"][..], &["commit", "-q", "--allow-empty", "-m", "c"]] {
        let status = std::process::Command::new("git")
            .args(git)
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let mut url = "http://127.0.0.1:1".to_owned();
    edit_config(dir, "kind = \"local\"", &format!("kind = \"local\"\ncloud_url = \"{url}\""));
    let scope = r#"{"error":"the ingest scope of this API key does not allow this request"}"#;
    // Cloud status and body, the replayed calls, the exit code, and the text.
    let cases = [
        (401, "", "/a", 2, "checks passed, but the report was refused (401): REPROIT_API_KEY"),
        (402, "", "/a", 2, "checks passed, but the report was refused (402): this org has no"),
        (403, scope, "/a", 2, "an ingest key cannot report check results (403)"),
        (401, "", "/a,/new", 3, "\nthe report was refused (401): REPROIT_API_KEY"),
        (500, "", "/a", 0, "WARNING: cannot report to Repro It Cloud"),
    ];
    for (status, body, calls, code, want) in cases {
        let next = fake_cloud(status, body);
        edit_config(dir, &url, &next);
        url = next;
        let env = [(CALLS_ENV, calls), ("REPROIT_API_KEY", "reproit_live_x")];
        let out = common::reproit(dir, &env, &["check", "--report"]);
        let shown = text(&out);
        assert_eq!(out.status.code(), Some(code), "{status}: {shown}");
        assert!(shown.contains(want), "{status}: {shown}");
        assert!(code != 3 || !shown.contains("checks passed"), "{shown}");
    }
}

#[tokio::test]
async fn an_app_that_never_listens_names_the_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &[]).await.1.to_string();
    edit_config(dir, "ready_timeout_ms = 30000", "ready_timeout_ms = 300");
    edit_config(dir, "port_env = \"PORT\"", "port_env = \"HTTP_PORT\"");
    let out = reproit(dir, "no_listen", &[&id]);
    let want = "within 300 ms. Make the app listen on $HTTP_PORT, or set [app] port_env or \
                ready_timeout_ms.";
    assert!(text(&out).contains(want), "{}", text(&out));
}

#[tokio::test]
async fn keep_with_value_stores_it_so_check_needs_no_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, id) = project(dir, &["/charge"]).await;
    let out = reproit(dir, "/charge", &["keep", &id.to_string(), "--value", "hostile=null"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let kept = project.load_check(&id).unwrap();
    assert_eq!(kept.ticks.values["hostile"][0], Value::Null);
    let check = reproit(dir, "/charge", &["check"]);
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
}
