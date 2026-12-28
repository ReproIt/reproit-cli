//! A masked request gets a verdict when a replay has reproduced the recorded result with it, and a
//! warning or no verdict before that. The app is this test binary.

use std::path::Path;

use reproit_cli::project::Project;
use reproit_record::{Body, Capture, ErrorIdentity, Kind};
use serde_json::{Value, json};

mod common;
use common::{reproit, text};

/// The status that the app answers. `500` is the recorded failure.
const STATUS: &str = "REPROIT_TEST_PROOF_STATUS";
const ONCE: &str = "Replay this capture once on the code without the fix";

/// A failed request whose body and `authorization` header were masked.
fn masked(ms: u64) -> Capture {
    let mut capture = common::failed_capture(ms, Some("t-proof"));
    capture.request.method = "POST".into();
    capture.request.headers = vec![("authorization".into(), "Bearer tok_0123456789abcdef".into())];
    capture.request.body = Body::Text(r#"{"secretPath":"tok_fedcba9876543210"}"#.into());
    capture
}

struct App {
    dir: tempfile::TempDir,
}

impl App {
    async fn with(capture: &Capture) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap().display().to_string();
        let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
        assert!(reproit(dir.path(), &[], &args).status.success());
        let project = Self { dir };
        project.save(capture).await;
        project
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    async fn save(&self, capture: &Capture) {
        let project = Project::at(self.path().to_path_buf()).unwrap();
        project.store.save(capture).await.unwrap();
    }

    /// The exit code and the JSON of `reproit <args> --json` against an app that answers
    /// `status`.
    fn run(&self, status: u16, args: &[&str]) -> (i32, Value, String) {
        let status = status.to_string();
        let json = [args, &["--json"]].concat();
        let out = reproit(self.path(), &[(STATUS, &status)], &json);
        let value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap(), value, text(&out))
    }
}

fn warning(json: &Value) -> &str {
    json["warning"].as_str().unwrap_or_default()
}

/// Defect A: a masked value made unchanged code answer 200.
#[tokio::test]
async fn a_fixed_that_no_replay_proved_says_so() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let (code, json, said) = project.run(200, &[&id]);
    assert_eq!((code, json["result"].as_str()), (0, Some("fixed")), "{said}");
    assert!(warning(&json).contains("body field `secretPath`"), "{said}");
    assert!(warning(&json).contains("gives still_fails"), "{said}");
    assert!(!warning(&json).contains("authorization") && json["note"].is_null(), "{said}");
    let out = reproit(project.path(), &[(STATUS, "200")], &[&id]);
    let said = text(&out);
    assert!(said.contains("WARNING: redaction changed") && !said.contains("bug fixed"), "{said}");
}

#[tokio::test]
async fn a_fixed_after_a_reproduced_failure_has_no_warning() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    assert_eq!(project.run(500, &[&id]).0, 1);
    let (code, json, said) = project.run(200, &[&id]);
    assert_eq!((code, json["note"].as_str()), (0, Some("bug fixed")), "{said}");
    assert!(json["warning"].is_null(), "{said}");
}

/// Defect B: a correct fix that answers 4xx got no verdict.
#[tokio::test]
async fn a_refusal_of_a_masked_request_needs_a_proof() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let (code, _, said) = project.run(422, &[&id]);
    assert_eq!(code, 2, "{said}");
    assert!(said.contains(ONCE) && said.contains("gives still_fails"), "{said}");
    assert!(!said.contains("verify-auth"), "{said}");
    assert_eq!(project.run(500, &[&id]).0, 1);
    let (code, json, said) = project.run(422, &[&id]);
    assert_eq!((code, json["result"].as_str()), (0, Some("fixed")), "{said}");
    assert!(warning(&json).contains("refuses the request with status 422"), "{said}");
    let (code, json, said) = project.run(302, &[&id]);
    assert_eq!(code, 0, "{said}");
    assert!(warning(&json).contains("redirects the request with status 302"), "{said}");
    for status in [401, 403] {
        let (code, _, said) = project.run(status, &[&id]);
        assert_eq!(code, 2, "{said}");
        assert!(said.contains("proves nothing without the secrets"), "{said}");
        assert!(said.contains("verify-auth"), "{said}");
    }
}

#[tokio::test]
async fn a_kept_check_takes_its_proof_to_a_fresh_clone() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let (code, _, said) = project.run(422, &["keep", &id]);
    assert_eq!(code, 2, "{said}");
    assert_eq!(project.run(500, &[&id]).0, 1);
    let out = reproit(project.path(), &[(STATUS, "422")], &["keep", &id]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    // A clone has the committed files and the key, and no state.
    let clone = tempfile::tempdir().unwrap();
    let from = project.path().join(".reproit");
    for file in ["config.toml", "local.key", "ca.pem", "ca.key", &format!("checks/{id}.cap")] {
        let to = clone.path().join(".reproit").join(file);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from.join(file), to).unwrap();
    }
    let out = reproit(clone.path(), &[(STATUS, "422")], &["check"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("PASS (1 checks)"), "{}", text(&out));
}

#[tokio::test]
async fn a_check_without_a_proof_is_as_before_or_says_more() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    Project::at(project.path().to_path_buf()).unwrap().write_check(&capture).unwrap();
    let out = reproit(project.path(), &[(STATUS, "200")], &["check"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("WARNING: redaction changed"), "{}", text(&out));
    let out = reproit(project.path(), &[(STATUS, "422")], &["check"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains(ONCE), "{id}: {}", text(&out));
}

#[tokio::test]
async fn a_changed_capture_does_not_inherit_the_proof() {
    let mut capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    assert_eq!(project.run(500, &[&id]).0, 1);
    capture.request.body = Body::Text(r#"{"secretPath":"tok_0000000000000009"}"#.into());
    project.save(&capture).await;
    let (code, _, said) = project.run(422, &[&id]);
    assert_eq!(code, 2, "{said}");
}

#[tokio::test]
async fn a_run_with_an_answer_or_a_value_is_no_proof() {
    let capture = masked(1_797_166_490_000);
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let answer = project.path().join("answer.json");
    std::fs::write(&answer, r#"{"status": 200, "body": {}}"#).unwrap();
    let answer = answer.display().to_string();
    for flags in [&["--answer", "http:get:0123456789ab", &answer][..], &["--value", "flag=1"]] {
        let args = [&[id.as_str()][..], flags].concat();
        let (code, _, said) = project.run(500, &args);
        assert_eq!(code, 1, "{said}");
        let (code, _, said) = project.run(422, &[&id]);
        assert_eq!(code, 2, "{flags:?}: {said}");
    }
    // A proof of a plain run counts for a run with a value.
    assert_eq!(project.run(500, &[&id]).0, 1);
    assert_eq!(project.run(422, &[&id, "--value", "flag=1"]).0, 0);
}

#[tokio::test]
async fn a_success_check_that_passed_once_gives_a_regression_on_a_refusal() {
    let mut capture = masked(1_797_166_490_000);
    capture.kind = Kind::Success;
    capture.outcome.status = 200;
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let (code, _, said) = project.run(404, &[&id]);
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("the code without the change") && said.contains("gives pass"), "{said}");
    assert_eq!(project.run(200, &[&id]).0, 0);
    let (code, json, said) = project.run(404, &[&id]);
    assert_eq!((code, json["result"].as_str()), (1, Some("regression")), "{said}");
}

#[tokio::test]
async fn a_trace_and_mcp_follow_the_same_rules() {
    let mut capture = masked(1_797_166_490_000);
    capture.outcome.error =
        Some(ErrorIdentity { kind: "Error".into(), message: "boom".into(), frame: None });
    let project = App::with(&capture).await;
    let id = capture.id.to_string();
    let trace = ["trace", "t-proof", "--service", "a=."];
    let (code, _, said) = project.run(422, &trace);
    assert_eq!(code, 2, "{said}");
    let (code, json, said) = project.run(200, &trace);
    assert_eq!(code, 0, "{said}");
    let report = &json["services"][0]["report"];
    assert!(warning(report).contains("body field `secretPath`"), "{said}");
    assert_eq!(project.run(500, &trace).0, 1);
    let (code, _, said) = project.run(422, &trace);
    assert_eq!(code, 0, "{said}");

    // The kept trace takes the proof with it.
    std::fs::write(
        project.path().join(".reproit/system.toml"),
        "[[service]]\nname = \"a\"\npath = \".\"\n",
    )
    .unwrap();
    let out = reproit(project.path(), &[(STATUS, "422")], &["keep", "t-proof"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    std::fs::remove_dir_all(project.path().join(".reproit/cache")).unwrap();
    let out = reproit(project.path(), &[(STATUS, "422")], &["check"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "replay", "arguments": {"id": id}}});
    let said = common::mcp(project.path(), &[(STATUS, "200")], &[call]);
    assert!(said.contains("redaction changed values"), "{said}");
}

#[test]
fn app() {
    let Ok(status) = std::env::var(STATUS) else { return };
    let status: u16 = status.parse().unwrap();
    common::serve(16, |_| {
        let error = (status == 500).then(|| json!({"kind": "Error", "message": "boom"}));
        let outcome = json!({"status": status, "error": error, "response": null});
        (status, Some(outcome), String::new())
    });
}
