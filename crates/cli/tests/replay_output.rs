//! What replay, keep, check, trace, and the MCP tools print about an app failure. The app is
//! this test binary again: `reproit` starts it, and `leak_app` then answers every request with
//! a 500 whose exception text holds a secret.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use reproit_cli::output;
use reproit_cli::project::Project;
use reproit_engine::RecordStats;
use reproit_record::{
    Body, Call, Capture, CaptureId, Effect, FORMAT, HttpResponse, Kind, PgStep, Reply, Ticks,
};
use serde_json::{Value, json};

/// The exception text of the app. Unset, `leak_app` does nothing. Empty: the app answers 200.
const LEAK_ENV: &str = "REPROIT_TEST_LEAK";
/// The body that `leak_app` sends (and reports to the shim as `outcome.response`) with 200.
const BODY_ENV: &str = "REPROIT_TEST_BODY";
/// Set: the app writes the text to stderr and exits before it listens.
const STDERR_ENV: &str = "REPROIT_TEST_STDERR_LEAK";
const MAX_CONNECTIONS: usize = 16;

fn reproit(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// A project whose app is `leak_app`, with a failed capture of `GET /x` in the sink.
async fn project(dir: &Path) -> (Project, Capture) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let init = reproit(dir, &[], &["init", "--", &exe, "--exact", "leak_app", "--nocapture"]);
    assert!(init.status.success(), "{init:?}");
    let ms = 1_797_166_490_000;
    let request = json!({"headers": [], "body": Body::default(), "method": "GET", "target": "/x"});
    let capture: Capture = serde_json::from_value(json!({"format": FORMAT,
        "id": CaptureId::new(ms, 1), "recorded_at_ms": ms, "op_id": "op", "request": request,
        "outcome": {"status": 500, "error": null}, "effects": [], "boot": [], "support": [],
        "ticks": Ticks::default(), "trace_id": "t-leak"}))
    .unwrap();
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    (project, capture)
}

/// Sends the tool calls to `reproit mcp` and returns everything it wrote to stdout.
fn mcp(dir: &Path, env: &[(&str, &str)], calls: &[(&str, Value)]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("mcp")
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (n, (name, arguments)) in calls.iter().enumerate() {
        let params = json!({"name": name, "arguments": arguments});
        let request =
            json!({"jsonrpc": "2.0", "id": n + 1, "method": "tools/call", "params": params});
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert!(child.wait().unwrap().success());
    out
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
    if let Ok(leak) = std::env::var(STDERR_ENV) {
        eprintln!("{leak}");
        std::process::exit(1);
    }
    let Ok(leak) = std::env::var(LEAK_ENV) else { return };
    let var = |name: &str| std::env::var(name).unwrap();
    let mut control = Shim::connect(&var("REPROIT_CONTROL"));
    let listener = TcpListener::bind(("127.0.0.1", var("PORT").parse::<u16>().unwrap())).unwrap();
    for stream in listener.incoming().take(MAX_CONNECTIONS) {
        let mut stream = stream.unwrap();
        let head = read_head(&mut stream);
        let op = head.lines().find_map(|l| l.strip_prefix("x-reproit-op: ")).map(str::to_owned);
        let Some(op) = op else { continue };
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        let ticks = control.frame(&json!({"id": 2, "t": "start", "op": op, "req": req}));
        // As `recordValue("opt_enabled", ...)` reads it: the flag is on unless replay says off.
        let opt_enabled = ticks["ticks"]["values"]["opt_enabled"][0].as_bool().unwrap_or(true);
        let failed = !leak.is_empty();
        let status = if failed { 500 } else { 200 };
        let error = failed.then(|| json!({"kind": "Error", "message": leak}));
        let body = std::env::var(BODY_ENV).unwrap_or_default();
        let body = if opt_enabled { body } else { r#"{"total_cents": 0}"#.to_owned() };
        let response = (!body.is_empty())
            .then(|| json!({"status": status, "headers": [], "body": {"text": body}}));
        let outcome = json!({"status": status, "error": error, "response": response});
        control.frame(&json!({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}}));
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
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

    fn frame(&mut self, frame: &Value) -> Value {
        writeln!(self.0.get_mut(), "{frame}").unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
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
            let step = PgStep { sql: (*sql).to_owned(), params: vec![], execute: true };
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
