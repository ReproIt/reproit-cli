//! A verdict that says too little gets a warning: a replay that fails for another reason than the
//! recorded one, and a failure that became a refused request. The app is this test binary again.

use std::path::Path;

use reproit_cli::project::Project;
use reproit_engine::Redactor;
use reproit_record::{Body, Capture, CaptureStatus, ErrorIdentity, Kind, Outcome};
use serde_json::{Value, json};

mod common;
use common::{failed_capture, reproit, text};

/// The `end` outcome that `app` gives, as JSON. Unset, `app` does nothing.
const OUTCOME_ENV: &str = "REPROIT_TEST_OUTCOME";

#[test]
fn app() {
    let Ok(outcome) = std::env::var(OUTCOME_ENV) else { return };
    let outcome: Value = serde_json::from_str(&outcome).unwrap();
    let status = u16::try_from(outcome["status"].as_u64().unwrap()).unwrap();
    common::serve(16, |_| (status, Some(outcome.clone()), String::new()));
}

fn error(kind: &str, message: &str) -> Value {
    json!({"kind": kind, "message": message, "frame": "app.js:3"})
}

fn outcome(status: u16, error: &Value) -> Value {
    json!({"status": status, "error": error})
}

/// Keeps `recorded` as a check, and in the sink. Returns the capture ID.
async fn project(dir: &Path, recorded: &Value, status: CaptureStatus) -> String {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    assert!(reproit(dir, &[], &args).status.success());
    let mut capture = failed_capture(1_797_166_490_000, Some("t-caveat"));
    capture.outcome = serde_json::from_value::<Outcome>(recorded.clone()).unwrap();
    capture.status = status;
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    project.write_check(&capture).unwrap();
    capture.id.to_string()
}

/// The exit code and stdout of `reproit <args>` while the app answers `now`.
fn run(dir: &Path, now: &Value, args: &[&str]) -> (Option<i32>, String) {
    let out = reproit(dir, &[(OUTCOME_ENV, &now.to_string())], args);
    (out.status.code(), text(&out))
}

fn json_of(dir: &Path, now: &Value, args: &[&str]) -> Value {
    let out = reproit(dir, &[(OUTCOME_ENV, &now.to_string())], args);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)))
}

#[tokio::test]
async fn another_failure_is_not_shown_as_the_recorded_one() {
    let recorded = outcome(500, &error("TypeError", "x is undefined"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir, &recorded, CaptureStatus::Failed).await;
    let boot = outcome(500, &error("BootError", "no authInfo password=CANARY1"));
    let json = json_of(dir, &boot, &[&id, "--json"]);
    // The result and the exit code stay, so scripts that read them keep working.
    assert_eq!(json["result"], "still_fails", "{json}");
    let different = &json["different_failure"];
    assert_eq!(different["recorded"], recorded, "{json}");
    assert_eq!(different["replayed"]["error"]["kind"], "BootError", "{json}");
    assert!(!json.to_string().contains("CANARY1"), "{json}");
    let runs: [&[&str]; 4] =
        [&[&id], &["check"], &["check", "--markdown"], &["trace", "t-caveat", "--service", "a=."]];
    for args in runs {
        let (code, shown) = run(dir, &boot, args);
        assert_eq!(code, Some(1), "{args:?}: {shown}");
        let want = "WARNING: different failure: the recorded one was status 500: TypeError: x is \
                    undefined at app.js:3";
        assert!(shown.contains(want), "{args:?}: {shown}");
    }
}

#[tokio::test]
async fn only_a_different_failure_gets_the_warning() {
    let failed = CaptureStatus::Failed;
    let type_error = outcome(500, &error("TypeError", "x is undefined"));
    let assert = json!({"status": 200, "error": null, "capture_reason": "two rows"});
    let id_error = |id: &str| outcome(500, &error("NotFound", &format!("no order {id}")));
    for (recorded, status, now, different) in [
        (&type_error, failed, type_error.clone(), false),
        // An ID or a masked secret in the message changes from run to run.
        (&id_error("a81bc81b-dead"), failed, id_error("77"), false),
        (&id_error("tok_0123456789abcdef"), failed, id_error("[REDACTED]"), false),
        (&assert, failed, assert.clone(), false),
        // With no recorded error, only the status can differ.
        (&outcome(500, &Value::Null), failed, type_error.clone(), false),
        (&outcome(503, &Value::Null), failed, type_error.clone(), true),
        (&type_error, failed, outcome(500, &error("TypeError", "y is null")), true),
        (&type_error, failed, outcome(500, &Value::Null), true),
        (&assert, failed, outcome(500, &Value::Null), true),
        (&type_error, CaptureStatus::ProcessCrashed, type_error.clone(), true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let id = project(tmp.path(), recorded, status).await;
        let json = json_of(tmp.path(), &now, &[&id, "--json"]);
        assert_eq!(json["result"], "still_fails", "{json}");
        assert_eq!(json.get("different_failure").is_some(), different, "{recorded} {json}");
        assert_eq!(json.get("warning").is_some(), different, "{recorded} {json}");
    }
}

/// The kinds that replay gives a crash itself.
#[test]
fn a_crash_that_crashes_again_is_the_same_failure() {
    let mut capture = failed_capture(1, None);
    capture.status = CaptureStatus::ProcessCrashed;
    capture.outcome = Outcome::process_crashed();
    for (kind, same) in [("app_exited", true), ("no_response", true), ("TypeError", false)] {
        let error = ErrorIdentity { kind: kind.into(), message: "m".into(), frame: None };
        let now = Outcome::new(500, Some(error));
        let found = reproit_cli::caveat::different_failure(&capture, &now, |e| e);
        assert_eq!(found.is_none(), same, "{kind}");
    }
}

#[tokio::test]
async fn a_failure_that_became_a_client_error_says_so_beside_fixed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let recorded = outcome(500, &error("TypeError", "x is undefined"));
    let id = project(dir, &recorded, CaptureStatus::Failed).await;
    let refused = outcome(422, &Value::Null);
    let json = json_of(dir, &refused, &[&id, "--json"]);
    assert_eq!((&json["result"], &json["status"]), (&json!("fixed"), &json!(422)), "{json}");
    assert!(json["warning"].as_str().unwrap().contains("status 422"), "{json}");
    let runs: [&[&str]; 4] =
        [&[&id], &["check"], &["keep", &id], &["trace", "t-caveat", "--service", "a=."]];
    for args in runs {
        let (code, shown) = run(dir, &refused, args);
        assert_eq!(code, Some(0), "{args:?}: {shown}");
        assert!(shown.contains("fixed (status 422, client error)"), "{args:?}: {shown}");
        assert!(shown.contains("WARNING: the app now refuses the request"), "{args:?}: {shown}");
    }
    let (code, shown) = run(dir, &outcome(200, &Value::Null), &[&id]);
    assert_eq!(code, Some(0));
    assert!(shown.contains("fixed: status 200") && !shown.contains("WARNING"), "{shown}");
}

/// A failed assert on a 404 that production already answered: the status is no news.
#[tokio::test]
async fn a_client_error_that_production_also_gave_has_no_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let recorded = json!({"status": 404, "error": null, "capture_reason": "row is there"});
    let id = project(tmp.path(), &recorded, CaptureStatus::Failed).await;
    let json = json_of(tmp.path(), &outcome(404, &Value::Null), &[&id, "--json"]);
    assert_eq!(json["result"], "fixed", "{json}");
    assert!(json.get("warning").is_none(), "{json}");
}

/// A check of `capture`, redacted as at record time, whose app is `app`.
async fn redacted_project(dir: &Path, mut capture: Capture) -> String {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    assert!(reproit(dir, &[], &args).status.success());
    Redactor::new(&[], &[]).redact(&mut capture);
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(&capture).await.unwrap();
    project.write_check(&capture).unwrap();
    capture.id.to_string()
}

/// `secretPath` holds a folder, but its name blocks its value.
fn with_secret_path(kind: Kind, status: u16) -> Capture {
    let mut capture = failed_capture(1_797_166_490_000, Some("t-caveat"));
    capture.request.method = "POST".into();
    capture.request.body = Body::Text(json!({"secretPath": "/", "name": "a"}).to_string());
    capture.kind = kind;
    capture.outcome = Outcome::new(status, None);
    capture
}

#[tokio::test]
async fn a_refusal_of_a_masked_request_is_no_verdict() {
    for (kind, recorded) in [(Kind::Failure, 500), (Kind::Success, 200)] {
        for status in [302, 404, 422] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let id = redacted_project(dir, with_secret_path(kind, recorded)).await;
            let now = outcome(status, &Value::Null);
            let runs: [&[&str]; 3] =
                [&[&id], &["check"], &["trace", "t-caveat", "--service", "a=."]];
            for args in runs {
                let (code, shown) = run(dir, &now, args);
                assert_eq!(code, Some(2), "{kind:?} {status} {args:?}: {shown}");
                assert!(shown.contains("body field `secretPath`"), "{args:?}: {shown}");
                assert!(shown.contains("[redact] inbound = false"), "{args:?}: {shown}");
                assert!(!shown.contains("tok_"), "{args:?}: {shown}");
            }
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "replay", "arguments": {"id": id}}});
            let env = now.to_string();
            let shown = common::mcp(dir, &[(OUTCOME_ENV, &env)], &[call]);
            assert!(shown.contains("body field `secretPath`"), "{shown}");
            assert!(shown.contains("\\\"result\\\":\\\"error\\\""), "{shown}");
        }
    }
}

#[tokio::test]
async fn a_masked_verify_auth_claim_is_no_verdict_with_an_exact_request() {
    let mut capture = with_secret_path(Kind::Failure, 500);
    capture.request.body = Body::Text("{}".into());
    // As an earlier version stored the claim, with `[redact] inbound = false`.
    capture.ticks.auth = vec![json!({"authTokenType": "tok_0123456789abcdef", "sub": "u1"})];
    let tmp = tempfile::tempdir().unwrap();
    let id = redacted_project(tmp.path(), capture).await;
    let (code, shown) = run(tmp.path(), &outcome(401, &Value::Null), &[&id]);
    assert_eq!(code, Some(2), "{shown}");
    assert!(shown.contains("verify_auth claim `authTokenType`"), "{shown}");
}

/// A verdict stays where no masked value can explain the answer: nothing is masked, the status is
/// the recorded one, or the answer is no refusal.
#[tokio::test]
async fn a_verdict_stays_where_no_masked_value_can_explain_it() {
    let mut plain = with_secret_path(Kind::Failure, 500);
    plain.request.body = Body::Text(json!({"name": "a"}).to_string());
    let masked_404 = || with_secret_path(Kind::Failure, 404);
    let mut same = masked_404();
    same.outcome.capture_reason = Some("empty list".into());
    let cases = [
        (plain, outcome(422, &Value::Null), 0, "fixed (status 422, client error)"),
        (same, outcome(404, &Value::Null), 0, "fixed"),
        (with_secret_path(Kind::Failure, 500), outcome(200, &Value::Null), 0, "fixed"),
        (with_secret_path(Kind::Success, 200), outcome(200, &Value::Null), 0, "PASS"),
        (
            with_secret_path(Kind::Success, 200),
            outcome(500, &error("TypeError", "x")),
            1,
            "a masked value can be the cause",
        ),
    ];
    for (capture, now, want, text) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let id = redacted_project(tmp.path(), capture).await;
        let (code, shown) = run(tmp.path(), &now, &[&id]);
        assert_eq!(code, Some(want), "{now}: {shown}");
        assert!(shown.to_lowercase().contains(&text.to_lowercase()), "{now}: {shown}");
    }
}
