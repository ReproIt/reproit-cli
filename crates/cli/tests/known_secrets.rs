//! A replayed app gets the exact database replies, so it can print a secret of the request that no
//! name and no pattern gives away. No output of a replay may hold it. The app is this test binary.

use std::path::Path;

use reproit_capsule::metadata;
use reproit_cli::export::{Keep, file, scrub};
use reproit_cli::project::Project;
use reproit_engine::Redactor;
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, Reply};
use serde_json::json;

#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
mod common;

use build::{pg, pg_rows};
use common::{reproit, text};

const APP_ENV: &str = "REPROIT_TEST_KNOWN_SECRET";
/// Set: the app also ends before it listens.
const DIES_ENV: &str = "REPROIT_TEST_KNOWN_DIES";
const LONG: &str = "correct horse battery";
const SHORT: &str = "pw42x";

/// The request holds both secrets, and a row holds them under a name that says nothing.
fn failed(secret_param: &str) -> Capture {
    let mut capture = common::failed_capture(1_797_166_490_000, Some("t-known"));
    capture.request.method = "POST".into();
    capture.request.body = Body::Text(json!({"password": LONG, "cvv": SHORT}).to_string());
    let rows = pg_rows(&["note"], &[&[Some(LONG)], &[Some(SHORT)]]);
    capture.effects = vec![pg("SELECT note FROM notes WHERE x = $1", &[secret_param], &rows)];
    Redactor::new(&[], &[]).redact(&mut capture);
    capture
}

async fn project(dir: &Path) -> Capture {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    assert!(reproit(dir, &[], &args).status.success());
    let capture = failed(LONG);
    assert_eq!(capture.kept_secrets.len(), 2, "{:?}", capture.kept_secrets);
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    project.write_check(&capture).unwrap();
    capture
}

#[tokio::test]
async fn no_output_of_a_replay_holds_a_secret_of_the_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir).await.id.to_string();
    let leak = format!("duplicate key (note)=({LONG}) near '{SHORT}'");
    let runs: [&[&str]; 9] = [
        &[&id],
        &[&id, "--json"],
        &["check"],
        &["check", "--json"],
        &["check", "--markdown"],
        &["trace", "t-known", "--service", "a=."],
        &["trace", "t-known", "--service", "a=.", "--json"],
        &["show", &id],
        &["bugreport", &id],
    ];
    for dies in [false, true] {
        let mut env = vec![(APP_ENV, leak.as_str())];
        env.extend(dies.then_some((DIES_ENV, "1")));
        for args in runs {
            // Both streams, because a CI log keeps the lines of the app too.
            let shown = text(&reproit(dir, &env, args));
            assert!(!shown.contains(LONG) && !shown.contains(SHORT), "{args:?}: {shown}");
            let masked = shown.contains("[REDACTED]");
            assert!(masked || args[0] == "bugreport", "{args:?} lost the error: {shown}");
        }
    }
}

#[test]
fn an_exported_file_has_no_map_of_secrets() {
    let clean = scrub(&failed("1"), &[], &[], &Keep::default()).unwrap();
    assert!(clean.kept_secrets.is_empty());
    let wires: Vec<u8> = (clean.effects.iter())
        .flat_map(|Effect { reply, .. }| match reply {
            Reply::Postgres { wire } => wire.to_bytes().unwrap(),
            _ => unreachable!(),
        })
        .collect();
    let all = [file::encode(clean).unwrap(), wires].concat();
    let all = String::from_utf8_lossy(&all);
    assert!(!all.contains(LONG) && !all.contains(SHORT), "{all}");
}

#[test]
fn app() {
    let Ok(leak) = std::env::var(APP_ENV) else { return };
    println!("stdout {leak}");
    eprintln!("stderr {leak}");
    if std::env::var_os(DIES_ENV).is_some() {
        std::process::exit(1);
    }
    common::serve(16, |_| {
        let error = json!({"kind": "Error", "message": leak});
        (500, Some(json!({"status": 500, "error": error, "response": null})), String::new())
    });
}

/// An earlier version did not read compressed replies, so it left their secrets in the error.
#[tokio::test]
async fn a_capture_of_an_earlier_version_shows_no_secret_of_a_compressed_reply() {
    // `{"password": "Planted-br-zstd-9f3a", "items": []}`, compressed with brotli.
    const REPLY: &str = "ixaAeyJwYXNzd29yZCI6IlBsYW50ZWQtYnItenN0ZC05ZjNhIiwiaXRlbXMiOltdfQM=";
    const SECRET: &str = "Planted-br-zstd-9f3a";
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &[], &["init", "--", "true"]).status.success());
    let mut capture = common::failed_capture(1_797_166_490_000, None);
    capture.outcome.error = Some(ErrorIdentity {
        kind: "Error".to_owned(),
        message: format!("login failed for {SECRET}"),
        frame: None,
    });
    let headers = vec![("content-encoding".to_owned(), "br".to_owned())];
    let call = Call::Http {
        method: "GET".to_owned(),
        url: "https://api.example.com/x".to_owned(),
        headers: Vec::new(),
        body: Body::default(),
    };
    let reply =
        Reply::Http { status: 200, headers, body: Body::B64(REPLY.into()), trailers: vec![] };
    capture.effects = vec![Effect { key: call.key(), call, reply }];
    let id = capture.id.to_string();
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    for args in [&["list"][..], &["list", "--json"], &["show", &id], &["show", &id, "--json"]] {
        let shown = text(&reproit(dir, &[], args));
        assert!(!shown.contains(SECRET), "{args:?}: {shown}");
        assert!(shown.contains("login failed for tok_"), "{args:?}: {shown}");
    }
}

/// A claim name that holds `token` says nothing about its value, and the app compares it. A
/// Lambda recorder keeps no map of secrets, so its captures are tried too.
#[tokio::test]
async fn a_verify_auth_claim_stays_exact_and_no_output_shows_it() {
    const KIND: &str = "identity-access-token";
    const ID: &str = "7f3a1c9e-2b4d-4e8a-9c1f-5a6b7c8d9e0f";
    const VAULT: &str = "vault-secret-4411";
    for lambda in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let exe = std::env::current_exe().unwrap().display().to_string();
        let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
        assert!(reproit(dir, &[], &args).status.success());
        let mut capture = common::failed_capture(1_797_166_490_000, Some("t-known"));
        capture.ticks.auth = vec![json!({"authTokenType": KIND, "identityAccessTokenId": ID,
            "secret_id": VAULT, "sub": "u1"})];
        let exact = capture.ticks.auth.clone();
        let leak = format!("no identity {ID} of {KIND} with {VAULT}");
        let error = ErrorIdentity { kind: "Error".to_owned(), message: leak.clone(), frame: None };
        capture.outcome.error = Some(error);
        Redactor::new(&[], &[]).redact(&mut capture);
        assert_eq!(capture.ticks.auth, exact);
        if lambda {
            capture.kept_secrets.clear();
        }
        let project = Project::at(dir.to_path_buf()).unwrap();
        project.store.save(&capture).await.unwrap();
        project.write_check(&capture).unwrap();
        let id = capture.id.to_string();
        // Notices take the same texts as the Cloud metadata.
        let mut shown = vec![metadata(&Redactor::new(&[], &[]), &capture).to_string()];
        let runs: [&[&str]; 11] = [
            &["list"],
            &["list", "--json"],
            &["show", &id],
            &["show", &id, "--json"],
            &["bugreport", &id],
            &[&id],
            &[&id, "--json"],
            &["check", "--json"],
            &["trace", "t-known", "--service", "a=."],
            &["trace", "t-known", "--service", "a=.", "--json"],
            &["export", &id, "--out", "bug.cap", "--no-verify"],
        ];
        for args in runs {
            shown.push(text(&reproit(dir, &[(APP_ENV, &leak)], args)));
        }
        shown.push(std::fs::read_to_string(dir.join("bug.cap")).unwrap());
        for output in &shown {
            for secret in [KIND, ID, VAULT] {
                assert!(!output.contains(secret), "lambda {lambda}, {secret}: {output}");
            }
        }
    }
}

/// A field that the user configured is replaced in the claims too.
#[test]
fn a_configured_field_of_a_claim_is_replaced() {
    let mut capture = common::failed_capture(1, None);
    capture.ticks.auth = vec![json!({"email": "person@example.com", "sessionToken": "abc"})];
    Redactor::new(&[], &["email".to_owned()]).redact(&mut capture);
    let claims = &capture.ticks.auth[0];
    assert_ne!(claims["email"], "person@example.com");
    assert_eq!(claims["sessionToken"], "abc");
}
