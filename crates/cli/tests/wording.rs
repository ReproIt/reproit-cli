//! What a pass says about a bug check and about a success check, and the hint for a call that the
//! app makes while it starts. The app is this test binary again.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

use reproit_cli::project::Project;
use reproit_record::{Body, Call, Capture, CaptureId, Effect, HttpResponse, Kind, PgStep, Reply};
use serde_json::{Value, json};

mod common;
use common::{failed_capture, reproit, text};

/// The body that `wording_app` answers with 200. Unset, `wording_app` does nothing.
const BODY_ENV: &str = "REPROIT_TEST_WORDING_BODY";
/// SQL that `wording_app` sends before it listens: `exit:<sql>` also ends the app on an error.
const BOOT_ENV: &str = "REPROIT_TEST_WORDING_BOOT";
/// Set: the app sends this SQL while it handles the request.
const LATE_ENV: &str = "REPROIT_TEST_WORDING_LATE";
const BODY: &str = r#"{"total_cents": 2900}"#;
const MIGRATION: &str = "ALTER TABLE orders ADD COLUMN coupon text";
const HINT: &str = "Run migrations and warmup queries outside app boot, or skip them when \
                    REPROIT_MODE=replay";

/// The error text of a simple query on a new connection, or nothing when it worked.
fn query(sql: &str) -> String {
    let url = std::env::var("DATABASE_URL").unwrap();
    let addr = url.split('@').next_back().unwrap().split('/').next().unwrap();
    let addr = addr.trim_start_matches("postgres://").trim_start_matches("postgresql:");
    let mut stream = TcpStream::connect(addr).unwrap();
    let startup = b"\0\x03\0\0user\0t\0\0";
    let len = u32::try_from(startup.len() + 4).unwrap().to_be_bytes();
    stream.write_all(&[&len[..], startup].concat()).unwrap();
    read_reply(&mut stream);
    stream.write_all(&reproit_proxy::encode_msg(b'Q', &[sql.as_bytes(), b"\0"].concat())).unwrap();
    read_reply(&mut stream)
}

/// The `ErrorResponse` of the messages up to `ReadyForQuery`.
fn read_reply(stream: &mut TcpStream) -> String {
    let mut error = String::new();
    loop {
        let mut head = [0u8; 5];
        stream.read_exact(&mut head).unwrap();
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).unwrap();
        match head[0] {
            b'E' => error = String::from_utf8_lossy(&body).into_owned(),
            b'Z' => return error,
            _ => {}
        }
    }
}

#[test]
fn wording_app() {
    let Ok(body) = std::env::var(BODY_ENV) else { return };
    if let Ok(boot) = std::env::var(BOOT_ENV) {
        let (exits, sql) = boot.strip_prefix("exit:").map_or((false, &*boot), |sql| (true, sql));
        if !query(sql).is_empty() && exits {
            std::process::exit(1);
        }
    }
    common::serve(16, |_| {
        if let Ok(sql) = std::env::var(LATE_ENV) {
            query(&sql);
        }
        let response = json!({"status": 200, "headers": [], "body": {"text": body}});
        (200, Some(json!({"status": 200, "error": null, "response": response})), body.clone())
    });
}

fn project(dir: &Path) -> Project {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let app = ["--exact", "wording_app", "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &[&["init", "--", &exe][..], &app].concat());
    assert!(init.status.success(), "{init:?}");
    Project::at(dir.to_path_buf()).unwrap()
}

fn success(ms: u64, recorded: Option<&str>) -> Capture {
    let mut capture = failed_capture(ms, None);
    (capture.kind, capture.outcome.status) = (Kind::Success, 200);
    capture.outcome.response = recorded.map(|body| HttpResponse {
        status: 200,
        headers: vec![],
        body: Body::Text(body.to_owned()),
    });
    capture
}

/// The line of `text` that names `id`.
fn line_of<'a>(text: &'a str, id: &CaptureId) -> &'a str {
    text.lines().find(|line| line.contains(id.as_str())).expect(text)
}

#[test]
fn a_pass_says_what_it_shows() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let project = project(dir);
    let bug = failed_capture(1_797_166_490_000, None);
    let same = success(1_797_166_490_001, Some(BODY));
    // An authored success check holds no recorded response.
    let bare = success(1_797_166_490_002, None);
    for capture in [&bug, &same, &bare] {
        project.write_check(capture).unwrap();
    }
    let env = [(BODY_ENV, BODY)];
    let check = reproit(dir, &env, &["check"]);
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    let shown = String::from_utf8(check.stdout).unwrap();
    assert_eq!(line_of(&shown, &bug.id), format!("PASS [bug] {}: bug fixed", bug.id));
    let line = line_of(&shown, &same.id);
    let want = format!("PASS [success] {}: UNCHANGED, matches the recorded baseline", same.id);
    assert!(line.starts_with(&want) && line.ends_with("verify the expected behavior"), "{line}");
    let line = line_of(&shown, &bare.id);
    assert!(line.contains("No recorded response exists") && !line.contains("UNCHANGED"), "{line}");
    assert!(line.ends_with("verify the expected behavior"), "{line}");
    let last = shown.lines().last().unwrap();
    let want = "PASS (3 checks): 2 of them only checked for changes, not for correct behavior";
    assert_eq!(last, want);

    // The JSON keeps its fields and values. `note` is new.
    let json = reproit(dir, &env, &["check", "--json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["result"], "pass");
    let results: Vec<&Value> =
        json["checks"].as_array().unwrap().iter().map(|check| &check["result"]).collect();
    assert_eq!(results, ["fixed", "pass", "pass"]);
    assert_eq!(json["checks"][0]["note"], "bug fixed");
    assert!(json["checks"][1]["note"].as_str().unwrap().starts_with("UNCHANGED"), "{json}");
    let markdown = text(&reproit(dir, &env, &["check", "--markdown"]));
    assert!(markdown.contains("A success flow only checks for changes."), "{markdown}");
}

#[tokio::test]
async fn a_replay_says_what_it_shows() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let project = project(dir);
    let bug = failed_capture(1_797_166_490_000, None);
    let same = success(1_797_166_490_001, Some(BODY));
    for capture in [&bug, &same] {
        project.store.save(capture).await.unwrap();
    }
    let run = |body: &str, id: &CaptureId| reproit(dir, &[(BODY_ENV, body)], &[id.as_str()]);
    let shown = text(&run(BODY, &bug.id));
    assert!(shown.contains(&format!("{} fixed: status 200", bug.id)), "{shown}");
    assert!(!shown.contains("NOTE"), "{shown}");
    let shown = text(&run(BODY, &same.id));
    assert!(shown.contains(&format!("{} pass: status 200\n  NOTE: UNCHANGED", same.id)), "{shown}");
    let changed = run(r#"{"total_cents": 1}"#, &same.id);
    assert_eq!(changed.status.code(), Some(1));
    assert!(!text(&changed).contains("UNCHANGED"), "{}", text(&changed));
    // A run with bug checks only needs no caution.
    project.write_check(&bug).unwrap();
    let check = reproit(dir, &[(BODY_ENV, BODY)], &["check"]);
    let check = String::from_utf8(check.stdout).unwrap();
    assert!(check.trim_end().ends_with("PASS (1 checks)"), "{check}");
}

fn ran(sql: &str) -> Effect {
    let step = PgStep { sql: sql.to_owned(), execute: true, ..PgStep::default() };
    let wire =
        [reproit_proxy::Backend::command_complete("SELECT 0"), reproit_proxy::Backend::ready(b'I')];
    let reply = Reply::Postgres { wire: Body::from_bytes(&wire.concat()) };
    Effect::new(Call::Postgres { steps: vec![step] }, reply)
}

#[tokio::test]
async fn a_migration_at_startup_gets_a_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let project = project(dir);
    let mut capture = failed_capture(1_797_166_490_000, None);
    capture.effects = vec![ran("SELECT 1")];
    project.store.save(&capture).await.unwrap();
    project.write_check(&capture).unwrap();
    let id = capture.id.as_str();
    // The app can go on after the failed migration, or die before it listens.
    for boot in [MIGRATION.to_owned(), format!("exit:{MIGRATION}")] {
        let env = [(BODY_ENV, BODY), (BOOT_ENV, boot.as_str())];
        let out = reproit(dir, &env, &[id]);
        let shown = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(out.status.code(), Some(3), "{boot}: {}", text(&out));
        let hints: Vec<&str> = shown.lines().filter(|line| line.contains(HINT)).collect();
        assert_eq!(hints.len(), 1, "one line: {shown}");
        assert!(hints[0].starts_with("  hint: the app made this call at startup"), "{shown}");
        assert!(shown.contains(MIGRATION), "{shown}");
        for args in [&["check"][..], &["check", "--markdown"]] {
            let shown = text(&reproit(dir, &env, args));
            assert!(shown.contains(HINT), "{args:?}: {shown}");
            assert!(shown.contains("the code made a startup call that"), "{args:?}: {shown}");
        }
        let out = reproit(dir, &env, &[id, "--json"]);
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["diverged"]["startup"], true, "{json}");
        assert!(json["diverged"]["hint"].as_str().unwrap().ends_with(HINT), "{json}");
    }
}

#[tokio::test]
async fn a_changed_query_in_the_request_gets_no_startup_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let project = project(dir);
    let mut capture = failed_capture(1_797_166_490_000, None);
    // A recorded startup call replays, so it is no divergence.
    (capture.boot, capture.effects) = (vec![ran(MIGRATION)], vec![ran("SELECT 1")]);
    project.store.save(&capture).await.unwrap();
    let env = [(BODY_ENV, BODY), (BOOT_ENV, MIGRATION), (LATE_ENV, "SELECT 2")];
    let out = reproit(dir, &env, &[capture.id.as_str(), "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let shown = text(&reproit(dir, &env, &[capture.id.as_str()]));
    assert!(shown.contains("the code made a call that"), "{shown}");
    assert_eq!(
        (&json["result"], &json["diverged"]["startup"]),
        (&json!("diverged"), &json!(false))
    );
    assert!(json["diverged"]["hint"].is_null(), "{json}");
}
