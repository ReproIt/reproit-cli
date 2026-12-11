//! `check`, `reproit <id> --answer`, and `keep --answer` against a real app (decision 178). The app
//! records a failure, then its fix makes an http call that the capture does
//! not hold. Without an answer the check is `diverged` and fails. With the
//! answer that the printed command names, the check is `fixed` and lists the
//! answered call. A second fix first reads a table row that the capture
//! never read: seeded replay stops there as `incomplete`, and an answer of
//! rows makes it a seed row. The test binary is also the app: `app` is an
//! ignored test that runs only when `REPROIT_MODE` is set, because replay
//! passes no other variable.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderName};
use axum::routing::post;
use reproit_record::{Capture, Label, decode_capture};
use serde_json::{Value, json};

mod common;

const DEADLINE: Duration = Duration::from_secs(30);
/// The `REPROIT_REDACT_KEY` of the recording app: record mode needs one
/// (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

/// Fails before the fix. The fix charges the card first, a call that the
/// capture never recorded. The fix is a file, so replay of the same binary
/// runs the new code. A shop named `closed` refuses the order, which lets
/// `reproit <id> --set` change the replayed result.
async fn order() -> (StatusCode, &'static str) {
    if reproit::env::var("SHOP_NAME").is_ok_and(|name| name == "closed") {
        return (StatusCode::SERVICE_UNAVAILABLE, "closed");
    }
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

/// Fails before the fix, which reads the shipping price of a region and then
/// charges it: a query and an http call that the capture never recorded. In
/// seeded replay the pool goes to the seeded server, whatever the URL says.
async fn ship() -> (StatusCode, String) {
    if !Path::new("fixed").exists() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "no shipping".into());
    }
    let Ok(pool) = reproit::sqlx::PgPool::connect("postgres://app@db/shop").await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no database".into());
    };
    let sql = "SELECT shipping_cents FROM regions WHERE code = $1";
    let cents = reproit::sqlx::query_scalar::<_, i32>(sql).bind("EU");
    let Ok(Some(cents)) = cents.fetch_optional(&pool).await else {
        return (StatusCode::NOT_FOUND, "no region".into());
    };
    let charge = reproit::http::Client::new()
        .post("http://payments.test/charge")
        .json(&json!({"cents": cents}))
        .send()
        .await;
    match charge {
        Ok(response) if response.status().is_success() => (StatusCode::OK, "shipped".into()),
        _ => (StatusCode::BAD_GATEWAY, "payment failed".into()),
    }
}

/// The app of trial 13: each user gets an `api_secret` from a random call,
/// a live credential. Before the fix the request fails, and the error body
/// holds the secret too. The fix charges the card first, a call that the
/// capture never recorded.
async fn user() -> (StatusCode, [(HeaderName, &'static str); 1], String) {
    let secret = reproit::uuid::new_v4().to_string();
    let json = [(CONTENT_TYPE, "application/json")];
    if !Path::new("fixed").exists() {
        let body = json!({"error": "no payment", "api_secret": secret});
        return (StatusCode::INTERNAL_SERVER_ERROR, json, body.to_string());
    }
    let charge = reproit::http::Client::new()
        .post("http://payments.test/charge")
        .json(&json!({"cents": 100}))
        .send()
        .await;
    match charge {
        Ok(response) if response.status().is_success() => (
            StatusCode::OK,
            json,
            json!({"api_secret": secret}).to_string(),
        ),
        _ => (StatusCode::BAD_GATEWAY, json, "{}".to_owned()),
    }
}

/// Fails always, and the error body holds the name of the request: the
/// app of trial 13 section 8, where a name was recorded before a rule.
async fn greet(body: String) -> (StatusCode, [(HeaderName, &'static str); 1], String) {
    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let error = json!({"error": "no greeting", "name": request["name"]});
    let json = [(CONTENT_TYPE, "application/json")];
    (StatusCode::INTERNAL_SERVER_ERROR, json, error.to_string())
}

/// The partner call of trial 26. Nothing listens on the port, so the call
/// is recorded as an error, and replay serves it from the recording.
const PARTNER: &str = "http://127.0.0.1:9/charge";

async fn partner_call() -> bool {
    let client = reproit::http::Client::new();
    let charge = client
        .post(PARTNER)
        .json(&json!({"cents": 500}))
        .send()
        .await;
    charge.is_ok_and(|response| response.status().is_success())
}

/// Each charge makes the partner call and fails, so its operation is in the
/// prefix of a later capture.
async fn charge() -> (StatusCode, &'static str) {
    partner_call().await;
    (StatusCode::INTERNAL_SERVER_ERROR, "charged")
}

/// Reads the shop, then makes the partner call. The fix makes the call
/// before it reads the shop, so before the end of a recording cut after
/// the read.
async fn buy() -> (StatusCode, &'static str) {
    let fixed = Path::new("fixed").exists();
    let paid = fixed && partner_call().await;
    let _ = reproit::env::var("SHOP_NAME");
    if fixed {
        return if paid {
            (StatusCode::OK, "paid")
        } else {
            (StatusCode::BAD_GATEWAY, "no")
        };
    }
    partner_call().await;
    (StatusCode::INTERNAL_SERVER_ERROR, "no payment")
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
            .route("/ship", post(ship))
            .route("/users", post(user))
            .route("/greet", post(greet))
            .route("/charge", post(charge))
            .route("/buy", post(buy))
            .layer(reproit::Layer::new());
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

/// A key pair made at run time, so no private key is committed.
static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// A POST with `body` as JSON, or with no body when it is empty.
fn send_post(port: u16, path: &str, body: &str) {
    let deadline = Instant::now() + DEADLINE;
    let kind = if body.is_empty() {
        ""
    } else {
        "content-type: application/json\r\n"
    };
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let length = body.len();
            let request = format!(
                "POST {path} HTTP/1.1\r\nhost: x\r\n{kind}content-length: {length}\r\n\
                 connection: close\r\n\r\n{body}"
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

/// A project whose app is this test binary, and the ID of the failure it
/// recorded for a POST to `path`. `config` is added to `reproit.toml`.
fn recorded_failure(path: &str, config: &str) -> (tempfile::TempDir, String) {
    recorded_failure_of(path, "", config)
}

/// As `recorded_failure`, for a POST of the JSON `body`.
fn recorded_failure_of(path: &str, body: &str, config: &str) -> (tempfile::TempDir, String) {
    let (project, mut ids) = recorded_posts(&[(path, body)], config);
    (project, ids.remove(0))
}

/// One app run that records a failure for a POST to each of `paths`, and
/// the IDs in the order of `paths`.
fn recorded_failures(paths: &[&str], config: &str) -> (tempfile::TempDir, Vec<String>) {
    let posts: Vec<(&str, &str)> = paths.iter().map(|path| (*path, "")).collect();
    recorded_posts(&posts, config)
}

/// One app run that records a failure for each POST of `(path, body)`, and
/// the IDs in the order of `posts`.
fn recorded_posts(posts: &[(&str, &str)], config: &str) -> (tempfile::TempDir, Vec<String>) {
    let paths: Vec<&str> = posts.iter().map(|(path, _)| *path).collect();
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    // The shell quotes keep the backslashes of a Windows path, and the TOML
    // string needs each backslash doubled.
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let start = start.replace('\\', "\\\\");
    let config = format!(
        "[app]\nstart = \"{start}\"\n\n[sink]\npublic_key = \"{}\"\n{config}",
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let mut app = common::App(
        Command::new(&exe)
            .args(["--ignored", "--exact", "app", "--nocapture"])
            .current_dir(dir)
            .env("REPROIT_MODE", "record")
            .env("REPROIT_CONFIG", dir.join("reproit.toml"))
            .env("REPROIT_REDACT_KEY", REDACT_KEY)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let port = common::app_port(dir, &mut app.0);
    for (path, body) in posts {
        send_post(port, path, body);
    }
    let deadline = Instant::now() + DEADLINE;
    let route = |path: &str| format!("POST {path}");
    let ids = loop {
        let failures: Vec<Capture> = (captures(dir).into_iter())
            .filter(|c| c.label == Label::Failure)
            .collect();
        let id = |path: &&str| {
            let found = failures.iter().find(|c| c.target.name == route(path));
            found.map(|capture| capture.id.to_string())
        };
        if let Some(ids) = paths.iter().map(id).collect::<Option<Vec<_>>>() {
            break ids;
        }
        assert!(Instant::now() < deadline, "no failure capture");
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(app);
    (project, ids)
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

/// Replays the bug, which must still fail, and then makes the fix. A failure
/// is `fixed` only after such a replay (decision 252).
fn apply_fix(dir: &Path, id: &str) {
    let replayed = reproit(dir, &[id, "--no-sandbox"]);
    assert!(
        text(&replayed).contains(" still_fails "),
        "{}",
        text(&replayed)
    );
    std::fs::write(dir.join("fixed"), "").unwrap();
}

fn write(dir: &Path, name: &str, value: &Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, value.to_string()).unwrap();
    path.display().to_string()
}

#[test]
fn an_unrecorded_call_fails_check_until_it_is_answered() {
    let (project, id) = recorded_failure("/orders", "");
    let dir = project.path();
    apply_fix(dir, &id);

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
    let command = format!("reproit keep {id} --no-sandbox --answer {call_key} <file>");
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
    let port = ["keep", &id, "--no-sandbox", "--answer", &call_key];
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
        .filter(|e| e.is_answer())
        .collect();
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].call_key, call_key);
}

/// `reproit <id>` replays with the answers and prints the verdict, the call where
/// replay stopped with the `reproit <id>` flag that answers it, and the diff clues.
/// It keeps nothing.
#[test]
fn fix_names_the_stop_and_replays_with_the_answer() {
    let (project, id) = recorded_failure("/orders", "");
    let dir = project.path();
    apply_fix(dir, &id);
    let stopped = reproit(dir, &[&id, "--no-sandbox", "--json"]);
    assert!(stopped.status.success(), "{}", text(&stopped));
    let report: Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(report["verdict"], "diverged", "{report}");
    let call_key = report["stopped_at"]["call_key"].as_str().unwrap();
    let command = format!("reproit {id} --no-sandbox --answer {call_key} <file>");
    assert_eq!(report["stopped_at"]["command"], command.as_str());
    let route = "no stored success of route POST /orders";
    assert!(
        report["no_diff"].as_str().unwrap().contains(route),
        "{report}"
    );

    let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let paid = write(dir, "paid.json", &paid);
    let fixed = reproit(dir, &[&id, "--no-sandbox", "--answer", call_key, &paid]);
    let shown = text(&fixed);
    assert!(fixed.status.success(), "{shown}");
    assert!(
        shown.contains("fixed (1 answered call: POST payments.test/charge)"),
        "{shown}"
    );
    assert!(!dir.join("reproit/kept").exists(), "a replay keeps nothing");
}

/// `reproit <id> --set` takes a JSON pointer into the capture, as `keep --set` does,
/// and replay returns the new effect result.
#[test]
fn fix_set_changes_a_recorded_result() {
    let (project, id) = recorded_failure("/orders", "");
    let dir = project.path();
    let capture = captures(dir).into_iter().find(|c| c.id.as_str() == id);
    let effects = capture.unwrap().target.effects;
    let env = effects.iter().position(|e| e.kind().as_str() == "env");
    let set = format!(
        "/target/effects/{}/result={{\"ok\":{{\"value\":\"closed\"}}}}",
        env.unwrap()
    );
    let verdict = |args: &[&str]| {
        let fixed = reproit(dir, &[&[&id, "--no-sandbox", "--json"], args].concat());
        assert!(fixed.status.success(), "{}", text(&fixed));
        let report: Value = serde_json::from_slice(&fixed.stdout).unwrap();
        report["verdict"].as_str().unwrap().to_owned()
    };
    assert_eq!(verdict(&[]), "still_fails");
    assert_eq!(verdict(&["--set", &set]), "different_failure");
    let missing = reproit(dir, &[&id, "--no-sandbox", "--set", "/target/nothing=1"]);
    assert_eq!(missing.status.code(), Some(2), "{}", text(&missing));
}

/// Regression (trial 11): `port` wrote a check with no secret scan of the
/// new forms and printed no review list. Since trial 13 an answer goes
/// through the redaction of record, as a new expected outcome does
/// (decision 179), so a card in it is masked before the scan. The scan
/// still refuses what redaction does not mask, such as a cloud key.
#[test]
fn a_port_masks_card_numbers_refuses_keys_and_lists_the_stored_fields() {
    let (project, id) = recorded_failure("/orders", "");
    let dir = project.path();
    apply_fix(dir, &id);
    let json = reproit(dir, &["check", &id, "--no-sandbox", "--json"]);
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    let call_key = result[0]["stopped_at"]["call_key"].as_str().unwrap();
    let port = ["keep", &id, "--no-sandbox", "--answer", call_key];
    let answer = |name: &str, value: Value| {
        let answer = json!({"ok": {"status": 200, "headers": [],
            "body": {"encoding": "json", "value": value}}});
        write(dir, name, &answer)
    };

    // A key that the scan finds and redaction does not mask is refused.
    let key = format!("{}{}", "AKIA", "ABCDEFGHIJKLMNOP");
    let refused = reproit(
        dir,
        &[&port[..], &[&answer("key.json", json!({"note": key}))]].concat(),
    );
    let shown = text(&refused);
    assert!(!refused.status.success(), "{shown}");
    assert!(shown.contains("/value/note: AWS access key"), "{shown}");
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());

    // Each card form in the answer is masked. A card is a number of 13 to
    // 19 digits that passes the Luhn check, with one kind of separator. A
    // run that fails the Luhn check, Luhn-valid runs of 12 and 20 digits, a
    // number that mixes separators, a date, and a version are not cards.
    // The card and date are under `printed`: `expiry` hides its whole value.
    let cards = [
        "4111.1111.1111.1111",
        "6759649826438453",
        "8170123456789012",
        "6759649826438453003",
        "5555/5555/5555/4444",
        "4012  8888  8888  1881",
    ];
    let value = json!({"pan": 4_111_111_111_111_111_u64, "dotted": cards[0],
        "maestro": cards[1], "rupay": cards[2], "maestro_19": cards[3],
        "slashed": cards[4], "spaced": cards[5], "mixed": "5105 1051-0510.5100",
        "date": "2024/01/15", "version": "1.2.3.4",
        "printed": "4012 8888 8888 1881 12/25", "card_path": "/cards/4012888888881881/2",
        "long_date": "2024/01/15/2025/02/13", "long_version": "1.2.3.4.5.6.7.8.9.1.2.3.3",
        "paid": true, "price": 4111.11, "ref": "6759649826438454",
        "short": 411_111_111_117_u64, "long": "12345678901234567894"});
    let ported = reproit(dir, &[&port[..], &[&answer("cards.json", value)]].concat());
    let shown = text(&ported);
    assert!(ported.status.success(), "{shown}");
    assert!(
        shown.contains("  stored fields (review before you commit):\n"),
        "{shown}"
    );
    let kept = std::fs::read_to_string(dir.join(format!("reproit/kept/{id}.json"))).unwrap();
    for card in cards
        .iter()
        .chain(&["4111111111111111", "4012888888881881"])
    {
        assert!(!kept.contains(card), "the kept check holds {card}");
    }
    // A card inside a longer run is masked, and then the whole text gets
    // its default mask (decision 244). A plain version stays.
    for rest in [" 12/25\"", "\"/cards/", "\"2024/01/15/2025/02/13\""] {
        assert!(!kept.contains(rest), "the kept check holds {rest}");
    }
    assert!(kept.contains("\"1.2.3.4.5.6.7.8.9.1.2.3.3\""), "{kept}");
    let place = "effect 1 http (answered) result $.ok.body.value";
    let masked = [
        "pan",
        "dotted",
        "maestro",
        "rupay",
        "maestro_19",
        "slashed",
        "spaced",
        // Not cards, but not plain either: default masking (decision 244).
        "mixed",
        "date",
    ];
    for name in masked {
        assert!(
            shown.contains(&format!("{place}.{name} = (redacted)")),
            "{name}: {shown}"
        );
    }
    for (name, kept) in [
        ("ref", "\"6759649826438454\""),
        ("short", "411111111117"),
        ("long", "\"12345678901234567894\""),
        ("version", "\"1.2.3.4\""),
        ("price", "4111.11"),
    ] {
        assert!(
            shown.contains(&format!("{place}.{name} = {kept}")),
            "{name}: {shown}"
        );
    }
    let json = reproit(dir, &["check", &id, "--no-sandbox"]);
    assert!(json.status.success(), "{}", text(&json));
}

/// The version 4 UUID that the SDK makes from 16 random bytes.
fn uuid_of(hex: &str) -> String {
    let mut bytes = hex::decode(hex).unwrap();
    (bytes[6], bytes[8]) = (bytes[6] & 0x0f | 0x40, bytes[8] & 0x3f | 0x80);
    let hex = hex::encode(bytes);
    let parts = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    parts.join("-")
}

/// Regression (trial 13, blocker 1): `port` wrote the recorded `api_secret`
/// of a user, a value from a random call, into the kept check three times.
/// `keep` gave such values fresh bytes, and `port` did not. Now port writes
/// through the pipeline of keep: the check holds fresh bytes, its new
/// expected outcome holds their UUID, and `check` still passes.
#[test]
fn a_port_gives_random_values_fresh_bytes() {
    let (project, id) = recorded_failure("/users", "");
    let dir = project.path();
    let recorded = captures(dir).into_iter().find(|c| c.id.as_str() == id);
    let random = recorded.unwrap().target.effects.into_iter().find_map(|e| {
        let random = e.kind().as_str() == "random";
        random.then(|| e.result()["ok"].as_str().unwrap().to_owned())
    });
    let old_hex = random.expect("a random call in the capture");
    let old_uuid = uuid_of(&old_hex);
    apply_fix(dir, &id);
    let json = reproit(dir, &["check", &id, "--no-sandbox", "--json"]);
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    let call_key = result[0]["stopped_at"]["call_key"].as_str().unwrap();
    let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let paid = write(dir, "paid.json", &paid);
    let port = ["keep", &id, "--no-sandbox", "--answer", call_key, &paid];
    let ported = reproit(dir, &port);
    let shown = text(&ported);
    assert!(ported.status.success(), "{shown}");
    assert!(!shown.contains(&old_uuid), "{shown}");

    let path = dir.join(format!("reproit/kept/{id}.json"));
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(!kept.contains(&old_hex), "the kept check holds {old_hex}");
    assert!(!kept.contains(&old_uuid), "the kept check holds {old_uuid}");
    let kept = decode_capture(kept.as_bytes()).unwrap();
    let new_hex = kept.target.effects.iter().find_map(|e| {
        let random = e.kind().as_str() == "random";
        random.then(|| e.result()["ok"].as_str().unwrap().to_owned())
    });
    let new_uuid = uuid_of(&new_hex.unwrap());
    // The new expected outcome is the fixed response, with the new secret.
    let reproit_record::Body::Json { value } = &kept.expected.body else {
        panic!("{:?}", kept.expected.body);
    };
    assert_eq!(value["api_secret"], new_uuid.as_str(), "{value}");
    assert!(shown.contains(&format!("= {new_uuid:?}")), "{shown}");

    let check = reproit(dir, &["check", "--no-sandbox"]);
    let shown = text(&check);
    assert_eq!(check.status.code(), Some(0), "{shown}");
    assert!(shown.contains("ok   fixed"), "{shown}");
}

/// Regression (trial 13, section 8): a name recorded before the `$.name`
/// rule stayed in the kept check after `port --set` replaced it, and the
/// audit of the port stored it as the value before the change. Now each
/// value of the check goes through the rules of today, and the audit holds
/// a mask in place of the old value.
#[test]
fn a_port_that_replaces_a_name_stores_it_nowhere() {
    // One word is plain, so default masking leaves it (decision 244).
    let (project, id) = recorded_failure_of("/greet", r#"{"name": "DagHammar"}"#, "");
    let dir = project.path();
    let recorded = captures(dir).into_iter().find(|c| c.id.as_str() == id);
    let recorded = serde_json::to_string(&recorded.unwrap()).unwrap();
    assert!(
        recorded.contains("DagHammar"),
        "no rule masks the name at record"
    );
    let config = std::fs::read_to_string(dir.join("reproit.toml")).unwrap();
    let rule = "\n[redact]\nfields = [\"$.name\"]\n";
    std::fs::write(dir.join("reproit.toml"), format!("{config}{rule}")).unwrap();

    let set = "/target/input/body/value/name=\"Ann Example\"";
    let ported = reproit(dir, &["keep", &id, "--no-sandbox", "--set", set]);
    let shown = text(&ported);
    assert!(ported.status.success(), "{shown}");
    let change = "/target/input/body/value/name: (redacted) -> (redacted)";
    assert!(shown.contains(change), "{shown}");
    let kept = std::fs::read_to_string(dir.join(format!("reproit/kept/{id}.json"))).unwrap();
    for name in ["Dag", "Hammar", "Ann Example"] {
        assert!(!kept.contains(name), "the kept check holds {name}: {kept}");
        assert!(!shown.contains(name), "the output shows {name}: {shown}");
    }
    let kept = decode_capture(kept.as_bytes()).unwrap();
    let changes = &kept.ported.as_ref().unwrap().changes;
    assert_eq!(changes.len(), 1, "{changes:?}");

    let check = reproit(dir, &["check", &id, "--no-sandbox", "--json"]);
    let result: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(result[0]["verdict"], "still_fails", "{result}");
}

#[test]
fn an_answer_never_replaces_a_recorded_call() {
    let (project, id) = recorded_failure("/orders", "");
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
        &["keep", &id, "--no-sandbox", "--answer", &call_key, &answer],
    );
    let shown = text(&refused);
    assert_eq!(refused.status.code(), Some(2), "{shown}");
    assert!(
        shown.contains("already has a recording of this call"),
        "{shown}"
    );
    assert!(!dir.join(format!("reproit/kept/{id}.json")).exists());
}

/// Trial 26: a crash target cut off before a call that its prefix holds.
/// The unchanged app ends at the end of the recording (decision 266), so an
/// answer for the call is unused. A fix that makes the call before the end
/// stops there: the call is new in the target, and its answer is accepted.
#[test]
fn a_crash_target_cut_before_a_call_of_its_prefix_takes_an_answer() {
    let (project, ids) = recorded_failures(&["/charge", "/buy"], "");
    let dir = project.path();
    let id = &ids[1];
    let mut capture = captures(dir)
        .into_iter()
        .find(|c| c.id.as_str() == id)
        .unwrap();
    let is_call = |e: &reproit_record::Effect| e.kind().as_str() == "http";
    let call_key = capture
        .target
        .effects
        .iter()
        .find(|e| is_call(e))
        .unwrap()
        .call_key
        .clone();
    let held = |op: &reproit_record::Operation| op.effects.iter().any(|e| e.call_key == call_key);
    assert!(capture.prefix.iter().any(held), "the prefix holds the call");
    capture.target.effects.retain(|e| !is_call(e));
    capture.crash = Some(reproit_record::Crash {
        source: reproit_record::CrashSource::Crashed,
        kind: reproit_record::CrashKind::Unknown,
        memory_limit_bytes: None,
        peak_memory_bytes: None,
    });
    let seal = reproit_engine::sink::seal::Seal::parse(&SEAL.0).unwrap();
    let plain = reproit_record::encode_capture(&capture).unwrap();
    let file = dir.join(format!(".reproit/captures/{id}.json"));
    assert!(file.exists(), "{}", file.display());
    std::fs::write(file, seal.seal(&plain).unwrap()).unwrap();

    let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let paid = write(dir, "paid.json", &paid);
    let answered = [id, "--no-sandbox", "--answer", &call_key, &paid];
    let unused = reproit(dir, &answered);
    let shown = text(&unused);
    assert_eq!(unused.status.code(), Some(2), "{shown}");
    assert!(
        shown.contains("replay did not stop at this call"),
        "{shown}"
    );
    apply_fix(dir, id);

    let stopped = reproit(dir, &[id, "--no-sandbox", "--json"]);
    let report: Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(report["verdict"], "diverged", "{report}");
    let stop = &report["stopped_at"];
    assert_eq!(stop["call_key"], call_key.as_str(), "{report}");
    let answer = stop["answer"].as_str().unwrap();
    assert!(
        answer.starts_with("the call is new in this operation."),
        "{answer}"
    );
    assert!(!answer.contains("once more"), "{answer}");
    let fixed = reproit(dir, &answered);
    let shown = text(&fixed);
    assert!(fixed.status.success(), "{shown}");
    assert!(
        shown.contains("fixed (1 answered call: POST 127.0.0.1:9/charge)"),
        "{shown}"
    );
}
/// Local Postgres and Redis binaries for seeded replay: the directory of
/// `pg_ctl` and the `redis-server` program, from `REPROIT_TEST_PG_BIN` and
/// `REPROIT_TEST_REDIS` or from `PATH`.
fn local_servers() -> Option<(PathBuf, PathBuf)> {
    let on_path = |name: &str| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|file| file.is_file())
    };
    let bin = std::env::var_os("REPROIT_TEST_PG_BIN").map(PathBuf::from);
    let bin = bin.or_else(|| Some(on_path("pg_ctl")?.parent()?.to_path_buf()))?;
    let redis = std::env::var_os("REPROIT_TEST_REDIS").map(PathBuf::from);
    Some((bin, redis.or_else(|| on_path("redis-server"))?))
}

/// The value after `name: ` on the first line that has it.
fn field(text: &str, name: &str) -> String {
    let prefix = format!("{name}: ");
    let line = text
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix));
    line.unwrap_or_else(|| panic!("no {name} in {text}"))
        .to_owned()
}

/// Trial 10, bug 1: the fix reads a region that the capture never read,
/// then charges the shipping price.
#[test]
fn a_new_read_takes_rows_that_become_seed_rows() {
    let Some((bin, redis)) = local_servers() else {
        eprintln!("skipped: no pg_ctl and redis-server on PATH");
        return;
    };
    let (bin, redis) = (bin.display(), redis.display());
    let table = "CREATE TABLE regions (code text PRIMARY KEY, shipping_cents integer NOT NULL)";
    let seeded = format!(
        "\n[seeded]\npostgres = \"{bin}\"\nredis = \"{redis}\"\n\
         migrate = '''{bin}/psql \"$DATABASE_URL\" -q -c \"{table}\"'''\n"
    );
    let (project, id) = recorded_failure("/ship", &seeded);
    let dir = project.path();
    apply_fix(dir, &id);

    // No answer: seeded replay is `incomplete` at the read, and check fails.
    let check = reproit(dir, &["check", &id, "--no-sandbox", "--json"]);
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    let result: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(result[0]["verdict"], "incomplete", "{result}");
    let stop = &result[0]["stopped_at"];
    assert_eq!(stop["kind"], "database");
    let read_key = stop["call_key"].as_str().unwrap().to_owned();
    let port = format!("reproit keep {id} --no-sandbox");
    let command = format!("{port} --answer {read_key} <file>");
    assert_eq!(stop["command"], command.as_str(), "{stop}");
    assert!(
        stop["answer"]
            .as_str()
            .unwrap()
            .contains("primary key code"),
        "{stop}"
    );

    // A row with a column that the table does not have is refused.
    let wrong = write(
        dir,
        "wrong.json",
        &json!({"ok": {"rows": [{"code": "EU", "colour": 1}]}}),
    );
    let refused = reproit(
        dir,
        &["keep", &id, "--no-sandbox", "--answer", &read_key, &wrong],
    );
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    assert!(
        text(&refused).contains("regions has no column colour"),
        "{}",
        text(&refused)
    );

    // The rows answer the read. Replay then stops at the payment, and the
    // printed command keeps the first answer.
    let rows = json!({"ok": {"rows": [{"code": "EU", "shipping_cents": 500}]}});
    let rows = write(dir, "regions.json", &rows);
    let first = ["keep", &id, "--no-sandbox", "--answer", &read_key, &rows];
    let next = reproit(dir, &first);
    let shown = text(&next);
    assert_eq!(next.status.code(), Some(2), "{shown}");
    let pay_key = field(&shown, "call_key");
    let command = format!("{port} --answer {read_key} {rows} --answer {pay_key} <file>");
    assert_eq!(field(&shown, "answer it"), command, "{shown}");

    let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let paid = write(dir, "paid.json", &paid);
    let ported = reproit(dir, &[&first[..], &["--answer", &pay_key, &paid]].concat());
    let shown = text(&ported);
    assert!(ported.status.success(), "{shown}");
    let note = "2 answered calls: database SELECT shipping_cents FROM regions \
                WHERE code = $1, POST payments.test/charge)";
    assert!(shown.contains(note), "{shown}");
    let check = reproit(dir, &["check", "--no-sandbox"]);
    let shown = text(&check);
    assert_eq!(check.status.code(), Some(0), "{shown}");
    assert!(shown.contains(note), "{shown}");
}

/// Trial 13: in CI with no Docker and no local binaries, one seeded check
/// stopped the whole `check` run with exit code 2, and the other checks got
/// no verdict. Now each check gets its own result: the seeded one an error,
/// the other its verdict. The run still fails, with exit code 2.
#[test]
fn a_check_that_cannot_run_does_not_stop_the_others() {
    let (project, ids) = recorded_failures(&["/orders", "/ship"], "");
    let dir = project.path();
    std::fs::write(dir.join("fixed"), "").unwrap();
    // A PATH with no `docker` and no `podman`, and no machine paths.
    let no_tools = tempfile::tempdir().unwrap();
    let check_on = |json: bool, path: &Path| {
        let mut args = vec!["check", &ids[0], &ids[1], "--no-sandbox"];
        args.extend(json.then_some("--json"));
        Command::new(env!("CARGO_BIN_EXE_reproit"))
            .args(args)
            .current_dir(dir)
            .env("REPROIT_PRIVATE_KEY", &SEAL.1)
            .env("PATH", path)
            .env_remove("REPROIT_SEEDED_POSTGRES_BIN")
            .env_remove("REPROIT_SEEDED_REDIS_SERVER")
            .output()
            .unwrap()
    };
    let check = |json: bool| check_on(json, no_tools.path());
    let shown = check(false);
    let shown_text = text(&shown);
    assert_eq!(shown.status.code(), Some(2), "{shown_text}");
    assert!(shown_text.contains("FAIL diverged"), "{shown_text}");
    let error = "FAIL error";
    assert!(shown_text.contains(error), "{shown_text}");
    // The fix makes the first Postgres call, so seeded replay starts Postgres
    // only, and the error names only Postgres (decision 320).
    let needs = "seeded replay needs Docker or Podman, or local Postgres binaries: \
                 set REPROIT_SEEDED_POSTGRES_BIN on this machine";
    assert!(shown_text.contains(needs), "{shown_text}");
    let summary = "2 checked, 1 failed, 1 could not run";
    assert!(shown_text.contains(summary), "{shown_text}");

    let json = check(true);
    assert_eq!(json.status.code(), Some(2), "{}", text(&json));
    let results: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(results[0]["id"], ids[0].as_str());
    assert_eq!(results[0]["verdict"], "diverged", "{results}");
    assert_eq!(results[1]["id"], ids[1].as_str());
    assert_eq!(results[1]["route"], "POST /ship");
    assert!(results[1].get("verdict").is_none(), "{results}");
    let message = results[1]["error"].as_str().unwrap_or_default();
    assert!(message.contains(needs), "{results}");

    // A `docker` that is installed but does not answer, as a stopped Docker
    // Desktop: the error says so, with the first line of what it said.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let broken = tempfile::tempdir().unwrap();
        let docker = broken.path().join("docker");
        let script = "#!/bin/sh\necho 'Cannot connect to the Docker daemon' >&2\necho docker-second-line >&2\nexit 1\n";
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shown = text(&check_on(false, broken.path()));
        let silent = "docker was found but did not answer: Cannot connect to the Docker daemon";
        assert!(shown.contains(needs), "{shown}");
        assert!(shown.contains(silent), "{shown}");
        assert!(!shown.contains("docker-second-line"), "{shown}");
    }
}

/// Decision 340: with `DOCKER_HOST` on another machine, seeded replay starts
/// its containers there with no mount, no published port, and no network,
/// because the CLI reaches each server through a relay in its container.
/// Before, seeded replay stopped at once (decision 278, trial 28). A `docker`
/// stub records each call and refuses `run`. Strict replay needs no Docker, so
/// its check still gets its verdict.
#[test]
fn a_remote_docker_daemon_runs_seeded_containers_with_no_mount_or_port() {
    let (project, ids) = recorded_failures(&["/orders", "/ship"], "");
    let dir = project.path();
    std::fs::write(dir.join("fixed"), "").unwrap();
    let tools = tempfile::tempdir().unwrap();
    let exe = std::env::consts::EXE_SUFFIX;
    let docker = tools.path().join(format!("docker{exe}"));
    let calls = tools.path().join("calls");
    // The `docker_stub` example, an executable because Windows runs no
    // script as `docker`. Cargo builds it with all tests, in the `examples`
    // folder next to the CLI.
    let cli = Path::new(env!("CARGO_BIN_EXE_reproit"));
    let stub = cli
        .with_file_name("examples")
        .join(format!("docker_stub{exe}"));
    let copied = std::fs::copy(&stub, &docker);
    copied.unwrap_or_else(|e| {
        panic!(
            "{}: {e}. Build it with --example docker_stub",
            stub.display()
        )
    });
    let check = |id: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_reproit"));
        command.args(["check", id, "--no-sandbox"]).current_dir(dir);
        command.env("REPROIT_PRIVATE_KEY", &SEAL.1);
        command.env("REPROIT_TEST_DOCKER_CALLS", &calls);
        // `ps` and `hostname` for the leftover sweep, and the stub.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(tools.path().to_owned()).chain(std::env::split_paths(&path));
        command.env("PATH", std::env::join_paths(paths).unwrap());
        command.env("DOCKER_HOST", "ssh://nobody@unreachable.invalid");
        for name in ["POSTGRES_BIN", "MYSQL_BIN", "REDIS_SERVER", "MONGODB_BIN"] {
            command.env_remove(format!("REPROIT_SEEDED_{name}"));
        }
        command.output().unwrap()
    };
    let seeded = check(&ids[1]);
    let shown = text(&seeded);
    assert_eq!(seeded.status.code(), Some(2), "{shown}");
    assert!(shown.contains("refused"), "{shown}");
    assert!(
        !shown.contains("needs a Docker daemon on this machine"),
        "{shown}"
    );
    let ran = std::fs::read_to_string(&calls).unwrap_or_default();
    let run = ran
        .lines()
        .find(|line| line.starts_with("run "))
        .expect(&ran);
    assert!(run.contains("--network none"), "{run}");
    assert!(run.contains("docker.io/library/postgres:"), "{run}");
    for local in [" -v ", " -p ", "--user"] {
        assert!(!run.contains(local), "{run}");
    }

    let strict = check(&ids[0]);
    let shown = text(&strict);
    assert_eq!(strict.status.code(), Some(1), "{shown}");
    assert!(shown.contains("FAIL diverged"), "{shown}");
    assert!(!shown.contains("Docker"), "{shown}");
}
