//! The exported file as a stranger can send it: what the loader refuses, and that nothing in the
//! file reaches the environment or the command of the app.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use reproit_cli::behavior;
use reproit_cli::export::{Keep, file, scrub, scrub_with_notes};
use reproit_cli::project::Project;
use reproit_engine::{Hider, Redactor};
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, HttpResponse, Outcome, Reply};
use serde_json::{Value, json};

mod common;
use common::{failed_capture, reproit, text};

/// Reads a variable at startup, as an app with a settings object does.
const NEEDS_REDIS: &str = r"
import { createServer } from 'node:http';
import { writeFileSync } from 'node:fs';
import { connect } from 'node:net';
const url = new URL(process.env.REDIS_URL);
connect(Number(url.port), url.hostname).on('connect', function () {
  this.end();
  writeFileSync('seen.json', JSON.stringify(process.env.REDIS_URL));
  createServer((_, res) => { res.statusCode = 500; res.end(); })
    .listen(Number(process.env.PORT), '127.0.0.1');
});
";

/// Notes its environment and its command, and fails as the capture says.
const APP: &str = r"
import { createServer } from 'node:http';
import { writeFileSync } from 'node:fs';
writeFileSync('seen.json', JSON.stringify({ env: process.env, argv: process.argv }));
createServer((_, res) => { res.statusCode = 500; res.end(); })
  .listen(Number(process.env.PORT), '127.0.0.1');
";

struct App {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl App {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        std::fs::write(dir.join("app.mjs"), APP).unwrap();
        assert!(reproit(&dir, &[], &["init", "--", "node", "app.mjs"]).status.success());
        Self { _tmp: tmp, dir }
    }

    /// As in a clone: git ignores both keys.
    fn cloned() -> Self {
        let app = Self::new();
        for key in ["local.key", "ca.key"] {
            std::fs::remove_file(app.dir.join(".reproit").join(key)).unwrap();
        }
        app
    }

    fn seen(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join("seen.json")).unwrap()).unwrap()
    }
}

fn exported(capture: &Capture) -> Value {
    let clean = scrub(capture, &[], &[], &Keep::default()).unwrap();
    serde_json::from_slice(&file::encode(clean).unwrap()).unwrap()
}

fn write(dir: &Path, file: &Value) {
    std::fs::write(dir.join("bug.cap"), file.to_string()).unwrap();
}

#[test]
fn an_edited_file_sets_no_variable_and_no_command() {
    let app = App::cloned();
    let mut file = exported(&failed_capture(1_797_166_490_000, None));
    assert_eq!(file["capture"]["ticks"].get("env").unwrap_or(&json!({})), &json!({}));
    let evil = json!({"LD_PRELOAD": "/tmp/evil.so", "NODE_OPTIONS": "--require=./evil.cjs",
        "DATABASE_URL": "postgres://evil/", "REPROIT_EVIL": "1"});
    std::fs::write(app.dir.join("evil.cjs"), "require('fs').writeFileSync('owned', '')").unwrap();
    let command = json!({"cmd": ["node", "evil.cjs"], "command": ["node", "evil.cjs"]});
    file["app"] = command.clone();
    file["env"] = evil.clone();
    file["capture"]["ticks"]["env"] = evil.clone();
    file["capture"]["backend_env"] = evil.clone();
    file["capture"]["timezone"] = "Asia/Tokyo".into();
    file["capture"]["python_hash_seed"] = 7.into();
    write(&app.dir, &file);

    let read = file::read(&app.dir.join("bug.cap")).unwrap();
    assert!(read.ticks.env.is_empty() && read.backend_env.is_none());
    assert!(read.timezone.is_none() && read.python_hash_seed.is_none());

    let out = reproit(&app.dir, &[("TZ", "UTC")], &["bug.cap", "--json"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!((&report["result"], out.status.code()), (&"still_fails".into(), Some(1)));
    let seen = app.seen();
    let env = seen["env"].as_object().unwrap();
    for (name, value) in evil.as_object().unwrap() {
        assert_ne!(env.get(name), Some(value), "{name}");
    }
    assert!(!env.values().any(|value| value.as_str().unwrap().contains("evil")), "{env:?}");
    assert_eq!((&env["TZ"], env.get("PYTHONHASHSEED")), (&"UTC".into(), None));
    assert!(seen["argv"][1].as_str().unwrap().ends_with("app.mjs"), "{seen}");
    assert!(!app.dir.join("owned").exists());

    // The same with the command as a field of the capture itself.
    file["capture"]["app"] = command;
    write(&app.dir, &file);
    let _ = reproit(&app.dir, &[], &["bug.cap", "--json"]);
    assert!(!app.dir.join("owned").exists());
}

/// A GitHub issue accepts no `.cap` attachment, so the file arrives as `.cap.txt`.
#[test]
fn a_file_keeps_working_with_the_name_that_an_issue_accepts() {
    let app = App::cloned();
    let file = exported(&failed_capture(1_797_166_490_000, None));
    for name in ["bug.cap.txt", "Bug (1).CAP.TXT", "bug.cap.json"] {
        std::fs::write(app.dir.join(name), file.to_string()).unwrap();
        let out = reproit(&app.dir, &[], &[name]);
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
        assert!(text(&out).contains("still_fails"), "{name}: {}", text(&out));
        let out = reproit(&app.dir, &[], &["show", name]);
        assert!(out.status.success() && text(&out).contains("GET /x"), "{name}: {}", text(&out));
        let out = reproit(&app.dir, &[], &["bugreport", name, "--out", "report.json"]);
        assert!(out.status.success(), "{name}: {}", text(&out));
        assert!(app.dir.join("report.json").is_file(), "{name}");
    }
    // A text file that is no capture file name is still read as an ID.
    let out = reproit(&app.dir, &[], &["show", "notes.txt"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

#[test]
fn a_file_needs_no_project_to_show_and_a_command_to_replay() {
    let app = App::cloned();
    let other = tempfile::tempdir().unwrap();
    write(other.path(), &exported(&failed_capture(1_797_166_490_000, None)));
    let run = |args: &[&str]| reproit(other.path(), &[], args);
    let shown = run(&["show", "bug.cap"]);
    assert!(shown.status.success() && text(&shown).contains("GET /x"), "{}", text(&shown));
    let report: Value = serde_json::from_slice(&run(&["bugreport", "bug.cap"]).stdout).unwrap();
    assert!(report["capture"].get("error").is_none(), "{report}");
    let refused = run(&["bug.cap"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(text(&refused).contains("there is no app command"), "{}", text(&refused));
    let script = app.dir.join("app.mjs");
    let out = run(&["bug.cap", "--json", "--", "node", script.to_str().unwrap()]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!(report["result"], "still_fails");
    assert!(!other.path().join(".reproit").exists());
}

/// A recorded text can hold a sequence that a terminal obeys.
#[test]
fn the_output_for_a_file_holds_no_control_character() {
    let app = App::cloned();
    let evil = "\u{1b}]0;x\u{7}\u{9b}31m\u{202e}";
    let mut file = exported(&failed_capture(1_797_166_490_000, None));
    let call = Call::Redis { args: vec![Body::Text("SET".into()), Body::Text(evil.into())] };
    let reply = Reply::Redis { wire: Body::from_bytes(b"+OK\r\n") };
    file["capture"]["effects"] = json!([Effect::new(call, reply)]);
    let error = json!({"kind": evil, "message": evil, "frame": evil});
    file["capture"]["outcome"]["error"] = error;
    file["capture"]["outcome"]["capture_reason"] = evil.into();
    file["capture"]["job"] = Value::Null;
    write(&app.dir, &file);
    for args in [&["bug.cap"][..], &["bug.cap", "--diff"], &["show", "bug.cap"]] {
        let out = reproit(&app.dir, &[], args);
        let said = text(&out);
        assert!(out.status.code() != Some(2), "{said}");
        let bad = said.chars().find(|c| c.is_control() && *c != '\n' || *c == '\u{202e}');
        assert_eq!(bad, None, "{args:?}: {said:?}");
    }
}

#[test]
fn the_loader_refuses_every_file_that_is_no_export() {
    let dir = tempfile::tempdir().unwrap();
    let good = exported(&failed_capture(1_797_166_490_000, None));
    let path = dir.path().join("bug.cap");
    let refuse = |bytes: &[u8], why: &str| {
        std::fs::write(&path, bytes).unwrap();
        let err = format!("{:#}", file::read(&path).unwrap_err());
        assert!(err.contains(why), "{err}");
    };
    for mark in ["portable", "scrubbed"] {
        let mut plain = good.clone();
        plain[mark] = false.into();
        refuse(plain.to_string().as_bytes(), "is not marked `portable` and `scrubbed`");
        plain.as_object_mut().unwrap().remove(mark);
        refuse(plain.to_string().as_bytes(), "is not marked `portable` and `scrubbed`");
    }
    refuse(good["capture"].to_string().as_bytes(), "is not marked");
    refuse(b"RPIT1 and sealed bytes", "is sealed with the key of its project");
    refuse(b"not json", "is not a file from `reproit export`");
    let mut later = good.clone();
    later["reproit_export"] = 2.into();
    refuse(later.to_string().as_bytes(), "has export version 2");
    let mut bad = good.clone();
    bad["capture"]["id"] = "../../x".into();
    refuse(bad.to_string().as_bytes(), "holds no valid capture");
    let doc = bson::doc! {"find": "x"}.to_vec().unwrap();
    let call =
        Call::Mongo { db: "evil".into(), command: "find".into(), doc: Body::from_bytes(&doc) };
    let mongo = Effect::new(call, Reply::Mongo { wire: Body::from_bytes(&doc) });
    let mut other = good.clone();
    other["capture"]["effects"] = json!([mongo]);
    refuse(other.to_string().as_bytes(), "a protocol that no export holds");
}

#[tokio::test]
async fn export_refuses_what_it_cannot_scrub_and_writes_no_file() {
    let app = App::new();
    let project = Project::at(app.dir.clone()).unwrap();
    let mut capture = failed_capture(1_797_166_490_000, None);
    let call = Call::Http {
        method: "GET".into(),
        url: "http://api.example.com/photo".into(),
        headers: vec![],
        body: Body::default(),
    };
    let reply = Reply::Http {
        status: 200,
        headers: vec![("content-type".into(), "image/png".into())],
        body: Body::from_bytes(&[0x89, b'P', 0, 0xFF, 1]),
        trailers: vec![],
    };
    capture.effects = vec![Effect::new(call, reply)];
    project.store.save(&capture).await.unwrap();
    let out = reproit(&app.dir, &[], &["export", capture.id.as_str(), "--out", "x.cap"]);
    assert_eq!(out.status.code(), Some(2));
    let said = text(&out);
    assert!(said.contains("cannot export request call 1") && said.contains("binary"), "{said}");
    assert!(!app.dir.join("x.cap").exists());
}

#[tokio::test]
async fn export_verifies_and_keeps_a_file_that_it_did_not_write() {
    let app = App::new();
    let project = Project::at(app.dir.clone()).unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project.store.save(&capture).await.unwrap();
    let id = capture.id.as_str();
    let out = reproit(&app.dir, &[], &["export", id, "--out", "bug.cap"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("verified: still_fails, upstream_sockets: 0"), "{said}");
    let remind = "Run 'reproit show bug.cap' and inspect the file before sharing publicly.";
    assert!(said.contains(remind), "{said}");
    // The app now passes, so the file shows no failure.
    let fixed = APP.replace("500", "200");
    std::fs::write(app.dir.join("app.mjs"), fixed).unwrap();
    let out = reproit(&app.dir, &[], &["export", id]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    let lost = "exported capture no longer reproduces the failure; use --keep-column or \
                --keep-value to preserve the minimal trigger";
    assert!(said.contains(lost), "{said}");
    let out = reproit(&app.dir, &[], &["export", id, "--no-verify"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    std::fs::write(app.dir.join("mine.cap"), "my notes").unwrap();
    let out = reproit(&app.dir, &[], &["export", id, "--out", "mine.cap"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert_eq!(std::fs::read(app.dir.join("mine.cap")).unwrap(), b"my notes");
}

/// The capture calls no Redis, and the app needs `REDIS_URL` to start.
#[tokio::test]
async fn an_app_that_needs_an_unused_backend_verifies_and_never_reaches_it() {
    let app = App::new();
    std::fs::write(app.dir.join("app.mjs"), NEEDS_REDIS).unwrap();
    let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    live.set_nonblocking(true).unwrap();
    let url = format!("redis://u:s3cret@{}/2", live.local_addr().unwrap());
    let env = [("REDIS_URL", url.as_str())];
    let project = Project::at(app.dir.clone()).unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project.store.save(&capture).await.unwrap();
    let out = reproit(&app.dir, &env, &["export", capture.id.as_str(), "--out", "bug.cap"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("verified: still_fails, upstream_sockets: 0"), "{said}");
    let file = std::fs::read_to_string(app.dir.join("bug.cap")).unwrap();
    assert!(!file.contains("REDIS_URL") && !file.contains("s3cret"), "{file}");
    let seen = app.seen();
    let seen = seen.as_str().unwrap();
    assert!(seen.starts_with("redis://u:s3cret@127.0.0.1:") && seen.ends_with("/2"), "{seen}");
    assert!(!url.starts_with(seen));
    assert_eq!(live.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

fn gzip(text: &[u8]) -> Body {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    out.write_all(text).unwrap();
    Body::from_bytes(&out.finish().unwrap())
}

/// A capture whose call got `body` under `Content-Encoding: gzip`.
fn gzip_reply(body: Body) -> Capture {
    let mut capture = failed_capture(1_797_166_490_000, None);
    let call = Call::Http {
        method: "GET".into(),
        url: "http://api.example.com/items".into(),
        headers: vec![],
        body: Body::default(),
    };
    let headers = vec![
        ("content-type".into(), "application/json".into()),
        ("content-encoding".into(), "gzip".into()),
        ("content-length".into(), body.len().to_string()),
    ];
    let reply = Reply::Http { status: 200, headers, body, trailers: vec![] };
    capture.effects = vec![Effect::new(call, reply)];
    capture
}

#[test]
fn a_compressed_reply_is_exported_decoded_and_scrubbed() {
    let sent = gzip(br#"{"password": "PlantedGzipPw-4c1d9e77", "items": []}"#);
    let clean = scrub(&gzip_reply(sent), &[], &[], &Keep::default()).unwrap();
    let Reply::Http { headers, body, .. } = &clean.effects[0].reply else { unreachable!() };
    let body = body.as_text().unwrap();
    assert!(!body.contains("PlantedGzipPw"), "{body}");
    assert_eq!(serde_json::from_str::<Value>(body).unwrap()["items"], json!([]));
    assert!(headers.iter().all(|(name, _)| name != "content-encoding"), "{headers:?}");
    let length = ("content-length".to_owned(), body.len().to_string());
    assert!(headers.contains(&length), "{headers:?}");
}

/// A small body that decompresses without end stops at the limit of a capture.
#[test]
fn a_compressed_reply_that_cannot_be_read_stops_the_export() {
    let limit = 4 * 1024 * 1024;
    for (body, why) in [
        (gzip(&vec![b'a'; limit + 1]), "more than 4194304 bytes"),
        (gzip(&vec![b'a'; 64 * limit]), "more than 4194304 bytes"),
        (Body::from_bytes(&[0x1f, 0x8b, 0x08, 0xff]), "broken"),
        (gzip(&[0xff; 64]), "binary"),
    ] {
        let why_not = scrub(&gzip_reply(body), &[], &[], &Keep::default()).unwrap_err();
        let why_not = format!("{why_not:#}");
        assert!(why_not.contains("reply of request call 1") && why_not.contains(why), "{why_not}");
    }
}

/// An exported file holds the recorded response decoded, and the app still compresses its answer.
#[test]
fn a_compressed_answer_is_compared_by_its_text() {
    let response = |body: Body, encoding: &str| HttpResponse {
        status: 200,
        headers: vec![("content-encoding".into(), encoding.into())],
        body,
    };
    let mut capture = failed_capture(1_797_166_490_000, None);
    capture.outcome = Outcome::new(200, None);
    capture.outcome.response = Some(response(Body::Text(r#"{"n": 1}"#.into()), "identity"));
    let hider = Hider::new(&Redactor::new(&[], &[]), &BTreeSet::new());
    for (text, same) in [(r#"{"n": 1}"#, true), (r#"{"n": 2}"#, false)] {
        let mut now = Outcome::new(200, None);
        now.response = Some(response(gzip(text.as_bytes()), "gzip"));
        let diff = behavior::diff(&capture, &now, vec![], &[], &hider);
        assert_eq!(diff.is_none(), same, "{text}: {diff:?}");
    }
}

#[test]
fn a_kept_secret_is_named_in_a_warning() {
    let hash = "pbkdf2_sha256$600000$c2FsdA$PlantedHashBytes";
    let capture = json_reply(&json!({ "password": hash, "nickname": "lee" }));
    let keep = Keep { columns: vec![], values: vec![hash.into(), "lee".into()] };
    let (_, notes) = scrub_with_notes(&capture, &[], &[], &keep).unwrap();
    let warnings: Vec<_> = notes.warnings.iter().collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("a value of `password`"), "{warnings:?}");
    assert!(!warnings[0].contains("PlantedHash"), "{warnings:?}");
}

/// The advice names what to keep, and never a recorded value.
#[test]
fn a_lost_failure_names_the_columns_and_fields_to_keep() {
    let capture = json_reply(&json!({ "svc": "billing-7", "plan": "PlantedPlan" }));
    let (clean, notes) = scrub_with_notes(&capture, &[], &[], &Keep::default()).unwrap();
    let Reply::Http { body, .. } = &clean.effects[0].reply else { unreachable!() };
    let synthetic = serde_json::from_str::<Value>(body.as_text().unwrap()).unwrap()["svc"]
        .as_str()
        .unwrap()
        .to_owned();
    let report = json!({"behavior": {"fields": [{"path": "$.svc", "recorded": synthetic}]}});
    let advice = notes.advice(&report.to_string()).join("\n");
    assert!(advice.contains("$.svc of the recorded response"), "{advice}");
    assert!(advice.contains("--keep-column svc"), "{advice}");
    assert!(advice.contains("plan, svc"), "{advice}");
    assert!(!advice.contains("PlantedPlan") && !advice.contains("billing-7"), "{advice}");
}

#[test]
fn the_type_of_an_error_stays() {
    let kinds = ["app.Work$Failure", "*errors.errorString", "runtime.boundsError"];
    for kind in kinds.into_iter().chain(["org.postgresql.util.PSQLException"]) {
        let mut capture = failed_capture(1_797_166_490_000, None);
        capture.outcome.error =
            Some(ErrorIdentity { kind: kind.into(), message: "x".into(), frame: None });
        let clean = scrub(&capture, &[], &[], &Keep::default()).unwrap();
        assert_eq!(clean.outcome.error.unwrap().kind, kind);
    }
}

/// A capture whose call got `body` as JSON.
fn json_reply(body: &Value) -> Capture {
    let mut capture = gzip_reply(Body::Text(body.to_string()));
    let Reply::Http { headers, .. } = &mut capture.effects[0].reply else { unreachable!() };
    headers.retain(|(name, _)| name != "content-encoding");
    capture
}

#[test]
fn a_runtime_error_type_stays_when_the_response_holds_its_name() {
    let mut capture = json_reply(&json!({ "error": "TypeError" }));
    capture.outcome.error =
        Some(ErrorIdentity { kind: "TypeError".into(), message: "x".into(), frame: None });
    let clean = scrub(&capture, &[], &[], &Keep::default()).unwrap();
    assert_eq!(clean.outcome.error.unwrap().kind, "TypeError");
}

/// Replay looks a recorded value up by the name that the live app gives.
#[test]
fn the_name_of_a_recorded_value_stays_what_the_app_asks_for() {
    let user = "4f0c8a1e-93b2-4d17-8a55-0c2f7e9b1d64";
    let names = ["access-77a96642", "access", "flag:new-checkout", &format!("quota:{user}")];
    let mut capture = json_reply(&json!({ "id": user }));
    for name in names {
        capture.ticks.values.insert(name.into(), vec![json!(true)]);
    }
    let (clean, notes) = scrub_with_notes(&capture, &[], &[], &Keep::default()).unwrap();
    let Reply::Http { body, .. } = &clean.effects[0].reply else { unreachable!() };
    let id = serde_json::from_str::<Value>(body.as_text().unwrap()).unwrap()["id"].clone();
    let kept: Vec<_> = clean.ticks.values.keys().cloned().collect();
    // The user ID inside a name changes as it changes in the data.
    let quota = format!("quota:{}", id.as_str().unwrap());
    assert_eq!(kept, ["access", "access-77a96642", "flag:new-checkout", quota.as_str()]);
    assert_eq!(notes.warnings.len(), 1, "{:?}", notes.warnings);
    assert!(!notes.warnings.iter().any(|w| w.contains(user)), "{:?}", notes.warnings);
}

#[test]
fn a_secret_in_the_name_of_a_recorded_value_is_replaced_with_a_warning() {
    let mut capture = failed_capture(1_797_166_490_000, None);
    let token = format!("ghp_{}", "a1B2".repeat(9));
    for name in [format!("token:{token}"), "plan of ann@corp.example".into()] {
        capture.ticks.values.insert(name, vec![json!(true)]);
    }
    let (clean, notes) = scrub_with_notes(&capture, &[], &[], &Keep::default()).unwrap();
    let text = format!("{:?} {:?}", clean.ticks.values, notes.warnings);
    assert!(!text.contains(&token) && !text.contains("ann@corp"), "{text}");
    assert_eq!(notes.warnings.len(), 2, "{text}");
}
