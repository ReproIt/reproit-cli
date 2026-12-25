//! What replay, keep, check, trace, and the MCP tools print about an app failure. The app is
//! this test binary again: `reproit` starts it, and `leak_app` then answers every request with
//! a 500 whose exception text holds a secret.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use reproit_cli::output;
use reproit_cli::project::Project;
use reproit_engine::RecordStats;
use reproit_record::{Body, Call, Capture, Effect, HttpResponse, Kind, PgStep, Reply};
use serde_json::{Value, json};

mod common;
use common::{reproit, text};

/// The exception text of the app. Unset, `leak_app` does nothing. Empty: the app answers 200.
const LEAK_ENV: &str = "REPROIT_TEST_LEAK";
/// The body that `leak_app` sends (and reports to the shim as `outcome.response`) with 200.
const BODY_ENV: &str = "REPROIT_TEST_BODY";
/// Set: the app writes the text to stderr and exits before it listens.
const STDERR_ENV: &str = "REPROIT_TEST_STDERR_LEAK";
/// Set: the app waits this long (ms) to answer and sends no `end`, as one held at a breakpoint.
const SLEEP_ENV: &str = "REPROIT_TEST_SLEEP_MS";
/// A marker file. Missing: the app creates it and exits as if another process took its port.
const COLLIDE_ONCE_ENV: &str = "REPROIT_TEST_COLLIDE_ONCE";
/// A marker file. Missing: the app creates it, holds its port, answers one request with 200 as
/// the process that took the port would, then exits as if its own bind had failed.
const DECOY_ONCE_ENV: &str = "REPROIT_TEST_DECOY_ONCE";
const MAX_CONNECTIONS: usize = 16;

/// A project whose app is `leak_app`, with a failed capture of `GET /x` in the sink.
async fn project(dir: &Path) -> (Project, Capture) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "leak_app", "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &args);
    assert!(init.status.success(), "{init:?}");
    let capture = common::failed_capture(1_797_166_490_000, Some("t-leak"));
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    (project, capture)
}

/// Sends the tool calls to `reproit mcp` and returns everything it wrote to stdout.
fn mcp(dir: &Path, env: &[(&str, &str)], calls: &[(&str, Value)]) -> String {
    let requests: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(n, (name, arguments))| {
            let params = json!({"name": name, "arguments": arguments});
            json!({"jsonrpc": "2.0", "id": n + 1, "method": "tools/call", "params": params})
        })
        .collect();
    common::mcp(dir, env, &requests)
}

/// Runs every command that shows the app's exception and checks that none shows `canary`.
async fn assert_exception_text_is_redacted(leak: &str, canary: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, capture) = project(dir).await;
    let id = capture.id.to_string();
    let env = [(LEAK_ENV, leak)];
    // A kept check that now fails, for `check`.
    project.write_check(&capture).unwrap();
    let runs: [&[&str]; 7] = [
        &[&id],
        &[&id, "--json"],
        &["keep", &id],
        &["check"],
        &["check", "--json"],
        &["trace", "t-leak", "--service", "a=."],
        &["trace", "t-leak", "--service", "a=.", "--json"],
    ];
    for args in runs {
        let shown = text(&reproit(dir, &env, args));
        assert!(!shown.contains(canary), "{args:?} printed {canary}: {shown}");
        assert!(shown.contains("[REDACTED]"), "{args:?} lost the error: {shown}");
    }
    let calls = [("replay", json!({"id": id})), ("keep", json!({"id": id})), ("check", json!({}))];
    let shown = mcp(dir, &env, &calls);
    assert!(!shown.contains(canary), "mcp printed {canary}: {shown}");
    assert!(shown.contains("[REDACTED]"), "mcp lost the error: {shown}");
}

/// The same, for the app's stderr when it dies before it listens.
async fn assert_stderr_is_redacted(leak: &str, canary: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir).await.1.id.to_string();
    let shown = text(&reproit(dir, &[(STDERR_ENV, leak)], &[&id]));
    // The app's own stderr reaches the terminal live. Only the quoted tail is reproit's output.
    let (_, quoted) = shown.split_once("app output:").expect(&shown);
    assert!(!quoted.contains(canary), "stderr printed {canary}: {shown}");
    let calls = [("replay", json!({"id": id}))];
    let shown = mcp(dir, &[(STDERR_ENV, leak)], &calls);
    assert!(!shown.contains(canary), "mcp printed {canary}: {shown}");
}

macro_rules! canary {
    ($name:ident, $leak:expr, $canary:expr) => {
        #[tokio::test]
        async fn $name() {
            assert_exception_text_is_redacted($leak, $canary).await;
            assert_stderr_is_redacted($leak, $canary).await;
        }
    };
}

canary!(stripe_test_key, "charge failed for sk_test_CANARY0001abc", "CANARY0001");
canary!(stripe_restricted_key, "charge failed for rk_live_CANARY0002abc", "CANARY0002");
canary!(cookie_header, "bad request Cookie: session=CANARY0003", "CANARY0003");
canary!(password_assignment, "login failed password=CANARY0004", "CANARY0004");
canary!(reproit_key_assignment, "env has REPROIT_KEY=CANARY0005", "CANARY0005");
canary!(bearer_token, "upstream said Bearer CANARY0006", "CANARY0006");
canary!(
    database_url_userinfo,
    "cannot connect to postgres://user:CANARY0007@db.internal:5432/app",
    "CANARY0007"
);
canary!(
    presigned_signature,
    "GET https://b.s3.amazonaws.com/k?X-Amz-Signature=CANARY0008&X-Amz-Expires=60 failed",
    "CANARY0008"
);

#[tokio::test]
async fn keep_over_mcp_keeps_the_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (_project, capture) = project(dir).await;
    let id = capture.id.to_string();
    let calls = [("keep", json!({"id": id, "name": "no coupon"}))];
    let shown = mcp(dir, &[(LEAK_ENV, "")], &calls);
    assert!(shown.contains(".reproit/checks/f-"), "{shown}");
    let list = reproit(dir, &[], &["list", "--kept", "--json"]);
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["bugs"][0]["name"], "no coupon", "{list}");
}

#[tokio::test]
async fn list_kept_shows_kept_traces() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (_project, _capture) = project(dir).await;
    let trace = dir.join(".reproit/checks/trace-t-leak");
    std::fs::create_dir_all(&trace).unwrap();
    std::fs::write(trace.join("name"), "checkout cascade").unwrap();
    std::fs::write(trace.join("api.cap"), "x").unwrap();
    std::fs::write(trace.join("billing.cap"), "x").unwrap();
    for scope in ["--kept", "--all"] {
        let out = reproit(dir, &[], &["list", scope]);
        let shown = text(&out);
        assert!(shown.contains("[trace] checkout cascade (t-leak)  kept"), "{scope}: {shown}");
        let out = reproit(dir, &[], &["list", scope, "--json"]);
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let want = json!([{"trace_id": "t-leak", "name": "checkout cascade", "kept": true,
            "services": ["api", "billing"]}]);
        assert_eq!(json["traces"], want, "{scope}");
    }
    let sink = text(&reproit(dir, &[], &["list"]));
    assert!(!sink.contains("[trace]"), "{sink}");
    let only = serde_json::from_slice::<Value>(&reproit(dir, &[], &["list", "--json"]).stdout);
    assert_eq!(only.unwrap()["traces"], json!([]));
}

/// A failing kept trace names its trace ID and its real status in `check --markdown`, and is no
/// bug check. The trace JSON has no capture fields, so markdown must not read them.
#[tokio::test]
async fn markdown_shows_a_failing_kept_trace_by_its_id() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, capture) = project(dir).await;
    project.write_sealed(&dir.join(".reproit/checks/trace-t-leak/a.cap"), &capture).unwrap();
    std::fs::write(dir.join(".reproit/system.toml"), "[[service]]\nname = \"a\"\npath = \".\"\n")
        .unwrap();
    let out = reproit(dir, &[(LEAK_ENV, "boom")], &["check", "--markdown"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let shown = text(&out);
    assert!(shown.contains("### still_fails: `trace t-leak`"), "{shown}");
    assert!(shown.contains("status 500: Error: boom"), "{shown}");
    assert!(shown.contains("Verified 0 bug checks, 0 success flows, 1 traces."), "{shown}");
    assert!(!shown.contains("`?`") && !shown.contains("no status"), "{shown}");
}

/// Another process can take a free port before a trace service binds it. The trace replay then
/// tries again on new ports, as a single replay does, and does not report an error.
#[tokio::test]
async fn trace_replay_retries_a_port_that_another_process_took() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, capture) = project(dir).await;
    project.write_sealed(&dir.join(".reproit/checks/trace-t-leak/a.cap"), &capture).unwrap();
    std::fs::write(dir.join(".reproit/system.toml"), "[[service]]\nname = \"a\"\npath = \".\"\n")
        .unwrap();
    let marker = dir.join("collided").display().to_string();
    let env = [(LEAK_ENV, "boom"), (COLLIDE_ONCE_ENV, marker.as_str())];
    let out = reproit(dir, &env, &["check", "--markdown"]);
    let shown = text(&out);
    assert!(Path::new(&marker).exists(), "the first start did not collide: {shown}");
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(shown.contains("### still_fails: `trace t-leak`"), "{shown}");
}

/// Readiness sees the process that took the port listen, and that process answers the request
/// with 200, which alone would give the verdict `fixed`. The app's exit on `AddrInUse` shows the
/// race, so replay starts again on a new port and reaches the real verdict.
#[tokio::test]
async fn replay_retries_when_another_process_answered_on_the_taken_port() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir).await.1.id.to_string();
    let marker = dir.join("decoyed").display().to_string();
    let env = [(LEAK_ENV, "boom"), (DECOY_ONCE_ENV, marker.as_str())];
    let out = reproit(dir, &env, &[&id, "--json"]);
    let shown = text(&out);
    assert!(Path::new(&marker).exists(), "the first start did not collide: {shown}");
    let report: Value = serde_json::from_slice(&out.stdout).expect(&shown);
    assert_eq!(report["result"], "still_fails", "{shown}");
    assert_eq!(report["status"], 500, "{shown}");
}

#[test]
fn cooldown_warning_names_the_configured_cooldown() {
    let stats = RecordStats { suppressed_duplicates: 3, ..RecordStats::default() };
    let shown = output::suppressed(&stats, 60).unwrap();
    assert!(shown.contains("3 repeated failures were not captured"), "{shown}");
    assert!(shown.contains("last 60 s"), "{shown}");
    assert!(!shown.contains("0 captures every failure"), "{shown}");
    assert!(output::suppressed(&RecordStats::default(), 60).is_none());
}

#[test]
fn init_cloud_does_not_say_kept_when_it_rewrites_sink() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &[], &["init"]).status.success());
    let out = reproit(dir, &[], &["init", "--cloud", "http://127.0.0.1:9"]);
    let shown = text(&out);
    assert!(!shown.contains("kept"), "{shown}");
    assert!(shown.contains("updated [sink]"), "{shown}");
    // Without --cloud the config stays, and the output says so.
    let again = text(&reproit(dir, &[], &["init"]));
    assert!(again.contains("kept "), "{again}");
}

/// The app under replay. It runs only when `reproit` starts this binary with `LEAK_ENV` set.
#[test]
fn leak_app() {
    if let Ok(marker) = std::env::var(DECOY_ONCE_ENV)
        && std::fs::File::create_new(&marker).is_ok()
    {
        common::decoy_then_collide();
    }
    if let Ok(marker) = std::env::var(COLLIDE_ONCE_ENV)
        && std::fs::File::create_new(&marker).is_ok()
    {
        eprint!("{}", common::NODE_BIND_ERROR);
        std::process::exit(1);
    }
    if let Ok(leak) = std::env::var(STDERR_ENV) {
        eprintln!("{leak}");
        std::process::exit(1);
    }
    let Ok(leak) = std::env::var(LEAK_ENV) else { return };
    common::serve(MAX_CONNECTIONS, |ticks| {
        // As `recordValue("opt_enabled", ...)` reads it: the flag is on unless replay says off.
        let opt_enabled = ticks["ticks"]["values"]["opt_enabled"][0].as_bool().unwrap_or(true);
        let sleep_ms = std::env::var(SLEEP_ENV).map_or(0, |ms| ms.parse().unwrap());
        std::thread::sleep(Duration::from_millis(sleep_ms));
        let failed = !leak.is_empty();
        let status = if failed { 500 } else { 200 };
        let error = failed.then(|| json!({"kind": "Error", "message": leak}));
        let body = std::env::var(BODY_ENV).unwrap_or_default();
        let body = if opt_enabled { body } else { r#"{"total_cents": 0}"#.to_owned() };
        let response = (!body.is_empty())
            .then(|| json!({"status": status, "headers": [], "body": {"text": body}}));
        let outcome = json!({"status": status, "error": error, "response": response});
        (status, (sleep_ms == 0).then_some(outcome), body)
    });
}

/// A project as from `project`, with `from` replaced by `to` in its config. Returns the ID.
async fn project_with(dir: &Path, from: &str, to: &str) -> String {
    let id = project(dir).await.1.id.to_string();
    let config = dir.join(".reproit/config.toml");
    std::fs::write(&config, std::fs::read_to_string(&config).unwrap().replacen(from, to, 1))
        .unwrap();
    id
}

/// Exit code, result, upstream sockets, and message of `reproit <id> --json <args>`. Its JSON is
/// the last stdout line: with `--debug` the app's stdout comes first.
fn replay_json(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Value {
    let out = reproit(dir, env, &[&args[..1], &["--json"], &args[1..]].concat());
    let last = String::from_utf8_lossy(&out.stdout).lines().last().unwrap_or_default().to_owned();
    let json: Value = serde_json::from_str(&last).unwrap_or_else(|_| panic!("{}", text(&out)));
    json!([out.status.code(), json["result"], json["upstream_sockets"], json["message"]])
}

#[tokio::test]
async fn debug_runs_the_command_after_the_dashes_instead_of_the_config_one() {
    let tmp = tempfile::tempdir().unwrap();
    let id = project_with(tmp.path(), "command = [", r#"command = ["false", "#).await;
    let exe = std::env::current_exe().unwrap().display().to_string();
    let env = [(LEAK_ENV, "")];
    assert_eq!(replay_json(tmp.path(), &env, &[&id])[1], "error");
    let app = [
        &id,
        "--debug",
        "--",
        &exe,
        "--exact",
        "leak_app",
        "--nocapture",
        "--",
        "--port",
        "${PORT}",
    ];
    assert_eq!(replay_json(tmp.path(), &env, &app), json!([0, "fixed", 0, null]));
}

#[tokio::test]
async fn debug_waits_past_the_request_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let id = project_with(tmp.path(), "request_timeout_ms = 30000", "request_timeout_ms = 100");
    let id = id.await;
    let env = [(LEAK_ENV, "boom"), (SLEEP_ENV, "300")];
    let normal = replay_json(tmp.path(), &env, &[&id]);
    assert_eq!(normal[0], 2, "{normal}");
    assert!(normal[3].as_str().unwrap().contains("did not answer within 100 ms"), "{normal}");
    let debug = replay_json(tmp.path(), &env, &[&id, "--debug"]);
    assert_eq!(debug, json!([1, "still_fails", 0, null]));
}

/// A failure capture with a recorded call that the app answers 200 without making is no `fixed`:
/// the replayed request never reached the failing code, as when redaction masked a cookie.
#[tokio::test]
async fn failure_answered_early_without_the_recorded_calls_gets_no_verdict() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, mut capture) = project(dir).await;
    let step =
        PgStep { sql: "SELECT 1".to_owned(), params: vec![], execute: true, ..PgStep::default() };
    let reply = Reply::Postgres { wire: Body::default() };
    capture.effects = vec![Effect::new(Call::Postgres { steps: vec![step] }, reply)];
    project.store.save(&capture).await.unwrap();
    let id = capture.id.to_string();
    let env = [(LEAK_ENV, "")];
    let shown = replay_json(dir, &env, &[&id]);
    assert_eq!(shown[0], 2, "{shown}");
    assert_eq!(shown[1], "error", "{shown}");
    let message = shown[3].as_str().unwrap();
    assert!(message.contains("without making any of the 1 recorded calls"), "{message}");
    assert!(message.contains("inbound = false"), "{message}");
}

const INSERT: &str = "INSERT INTO orders (total_cents) VALUES (2900)";

/// A kept success check that recorded `body` and the Postgres `statements`.
async fn success_check(dir: &Path, body: &str, statements: &[&str]) {
    let (project, mut capture) = project(dir).await;
    capture.kind = Kind::Success;
    capture.outcome.status = 200;
    let text = Body::Text(body.to_owned());
    capture.outcome.response = Some(HttpResponse { status: 200, headers: vec![], body: text });
    capture.effects = statements
        .iter()
        .map(|sql| {
            let step = PgStep {
                sql: (*sql).to_owned(),
                params: vec![],
                execute: true,
                ..PgStep::default()
            };
            Effect::new(
                Call::Postgres { steps: vec![step] },
                Reply::Postgres { wire: Body::default() },
            )
        })
        .collect();
    project.write_check(&capture).unwrap();
}

/// `reproit check` with the app answering `body`: text, JSON, and markdown output and exit code.
fn check_all(dir: &Path, body: &str) -> [Output; 3] {
    let env = [(LEAK_ENV, ""), (BODY_ENV, body)];
    ["--json", "--markdown", ""].map(|flag| {
        let args = ["check", flag].into_iter().filter(|a| !a.is_empty()).collect::<Vec<_>>();
        reproit(dir, &env, &args)
    })
}

#[tokio::test]
async fn success_check_fails_on_a_changed_response_field() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    success_check(dir, r#"{"total_cents": 2900}"#, &[]).await;
    let [json, markdown, plain] = check_all(dir, r#"{"total_cents": 290}"#);
    assert_eq!(json.status.code(), Some(1), "{json:?}");
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let want = json!([{"path": "$.total_cents", "recorded": 2900, "replayed": 290}]);
    assert_eq!(json["checks"][0]["behavior"]["fields"], want, "{json}");
    assert_eq!(json["checks"][0]["result"], "regression");
    let (markdown, plain) = (text(&markdown), text(&plain));
    for shown in [&markdown, &plain] {
        assert!(shown.contains("$.total_cents: recorded 2900, replayed 290"), "{shown}");
    }
    assert!(markdown.contains("0 bug checks, 1 success flows. upstream_sockets: 0"), "{markdown}");
    let mcp =
        mcp(dir, &[(LEAK_ENV, ""), (BODY_ENV, r#"{"total_cents": 290}"#)], &[("check", json!({}))]);
    assert!(mcp.contains("$.total_cents") && mcp.contains("2900"), "{mcp}");
}

#[tokio::test]
async fn success_check_fails_on_a_missing_write() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    success_check(dir, r#"{"ok": true}"#, &[INSERT]).await;
    let [json, markdown, plain] = check_all(dir, r#"{"ok": true}"#);
    assert_eq!(json.status.code(), Some(1), "{json:?}");
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let write = &json["checks"][0]["behavior"]["missing_writes"][0];
    assert!(write["key"].as_str().unwrap().starts_with("pg:insert:"), "{json}");
    assert_eq!(write["call"], INSERT);
    for shown in [text(&markdown), text(&plain)] {
        assert!(shown.contains("missing write: INSERT INTO orders"), "{shown}");
    }
}

#[tokio::test]
async fn success_check_passes_on_the_same_response_and_unused_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // A recorded read that the app skips is no write, so it is no regression.
    success_check(dir, r#"{"ok": true, "n": [1, 2]}"#, &["SELECT 1"]).await;
    let [json, markdown, plain] = check_all(dir, r#"{"n":[1,2],"ok":true}"#);
    for out in [&json, &markdown, &plain] {
        assert_eq!(out.status.code(), Some(0), "{}", text(out));
    }
    assert!(text(&plain).contains("PASS"), "{}", text(&plain));
}

#[tokio::test]
async fn behavior_diff_masks_secrets_of_the_replayed_response() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (recorded, live) in [
        (
            r#"{"total_cents": 2900}"#,
            r#"{"total_cents": 2900, "api_token": "CANARY9001", "n": "password=CANARY9002"}"#,
        ),
        ("ok", "ok password=CANARY9003 token=CANARY9004"),
    ] {
        success_check(dir, recorded, &[]).await;
        let env = [(LEAK_ENV, ""), (BODY_ENV, live)];
        let mut shown = check_all(dir, live).map(|o| text(&o)).concat();
        shown += &mcp(dir, &env, &[("check", json!({}))]);
        assert!(!shown.contains("CANARY"), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
    }
}

#[tokio::test]
async fn value_override_turns_a_passing_success_check_into_a_regression() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let body = r#"{"total_cents": 2900}"#;
    success_check(dir, body, &[]).await;
    let project = Project::at(dir.to_path_buf()).unwrap();
    let id = project.check_ids().unwrap()[0].clone();
    project.store.save(&project.load_check(&id).unwrap()).await.unwrap();
    let id = id.to_string();
    let env = [(LEAK_ENV, ""), (BODY_ENV, body)];
    assert_eq!(reproit(dir, &env, &["check"]).status.code(), Some(0));
    let flip = ["--value", "opt_enabled=false", "--json"];
    for args in [&["check", "--report"][..], &[id.as_str()]] {
        let out = reproit(dir, &env, &[args, &flip[..]].concat());
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(json.get("reported").is_none(), "a what-if run reached Cloud: {json}");
        let report = json["checks"].get(0).unwrap_or(&json);
        assert_eq!(report["result"], "regression", "{json}");
        assert_eq!(report["upstream_sockets"], 0, "{json}");
        let want = json!([{"path": "$.total_cents", "recorded": 2900, "replayed": 0}]);
        assert_eq!(report["behavior"]["fields"], want, "{json}");
    }
    let values = json!({"opt_enabled": false});
    let calls =
        [("check", json!({"values": values})), ("replay", json!({"id": id, "values": values}))];
    for line in mcp(dir, &env, &calls).lines() {
        let reply: Value = serde_json::from_str(line).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let report: Value = serde_json::from_str(text).unwrap();
        assert_eq!(report["result"], "regression", "{report}");
    }
}
