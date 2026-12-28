//! What `export` tells the user: which names to keep, and why it wrote no file. It never
//! prints a recorded value.

use reproit_cli::export::{Clues, Keep, scrub, scrub_with_notes};
use reproit_cli::project::Project;
use reproit_record::{Body, Call, Capture, Effect, Reply};
use serde_json::{Value, json};

mod common;
use common::{failed_capture, reproit, text};

/// A capture whose call got `body`.
fn json_reply(body: &Value) -> Capture {
    let mut capture = failed_capture(1_797_166_490_000, None);
    let call = Call::Http {
        method: "GET".into(),
        url: "http://api.example.com/items".into(),
        headers: vec![],
        body: Body::default(),
    };
    let headers = vec![("content-type".into(), "application/json".into())];
    let body = Body::Text(body.to_string());
    let reply = Reply::Http { status: 200, headers, body, trailers: vec![] };
    capture.effects = vec![Effect::new(call, reply)];
    capture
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
    let advice = notes.advice(&report.to_string(), &Clues::default(), |_| true).lines.join("\n");
    assert!(advice.contains("$.svc of the recorded response"), "{advice}");
    assert!(advice.contains("--keep-column svc"), "{advice}");
    assert!(advice.contains("plan, svc"), "{advice}");
    assert!(!advice.contains("PlantedPlan") && !advice.contains("billing-7"), "{advice}");
}

/// `note` repeats the password, so a file that keeps it would hold a private value.
const LEAKING: &str = r#"{"password":"Planted-99887766","note":"key Planted-99887766","svc":"a"}"#;

#[test]
fn the_advice_suggests_no_column_that_export_refuses_to_keep() {
    let capture = json_reply(&serde_json::from_str(LEAKING).unwrap());
    let takes = |name: &str| {
        let keep = Keep { columns: vec![name.into()], values: vec![] };
        scrub(&capture, &[], &[], &keep).is_ok()
    };
    let (clean, notes) = scrub_with_notes(&capture, &[], &[], &Keep::default()).unwrap();
    let Reply::Http { body, .. } = &clean.effects[0].reply else { unreachable!() };
    let advice = notes.advice(body.as_text().unwrap(), &Clues::default(), takes);
    assert_eq!(advice.cannot_keep, ["note"]);
    assert!(!advice.suggested.iter().any(|name| name == "note"), "{:?}", advice.suggested);
    let lines = advice.lines.join("\n");
    assert!(!lines.contains("--keep-column note") && lines.contains("cannot be kept"), "{lines}");
    assert!(!lines.contains("Planted"), "{lines}");
}

#[tokio::test]
async fn the_refusal_of_a_private_value_names_the_column_that_holds_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(reproit(dir, &[], &["init", "--", "node", "app.mjs"]).status.success());
    let project = Project::at(dir.to_owned()).unwrap();
    let capture = json_reply(&serde_json::from_str(LEAKING).unwrap());
    project.store.save(&capture).await.unwrap();
    let id = capture.id.as_str();
    let out = reproit(dir, &[], &["export", id, "--keep-column", "svc", "--keep-column", "note"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains("a private value is still in the export"), "{said}");
    assert!(said.contains("drop --keep-column note"), "{said}");
    assert!(!said.contains("drop --keep-column svc") && !said.contains("Planted"), "{said}");

    let out = reproit(dir, &[], &["export", id, "--no-verify", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!(json["replaced"], json!(["note", "password", "svc"]));
}

/// A value that the SQL holds too is most often a constant that the app compares. A replay that
/// is `fixed` names no value, so the request of the file counts too.
#[test]
fn the_names_that_the_evidence_points_to_come_first() {
    let body = json!({ "aaa": "PlantedFirst", "svc": "PlantedConstant" });
    let (clean, notes) = scrub_with_notes(&json_reply(&body), &[], &[], &Keep::default()).unwrap();
    let Reply::Http { body, .. } = &clean.effects[0].reply else { unreachable!() };
    let file: Value = serde_json::from_str(body.as_text().unwrap()).unwrap();
    let constant = file["svc"].as_str().unwrap();
    let sql = format!("SELECT 1 WHERE svc = '{constant}'");
    let advice =
        notes.advice(&file.to_string(), &Clues { sql: sql.clone(), ..Clues::default() }, |_| true);
    assert_eq!(advice.suggested, ["svc"]);
    assert!(advice.lines[1].ends_with("--keep-column svc"), "{:?}", advice.lines);
    assert!(advice.lines.last().unwrap().contains("aaa, svc"), "{:?}", advice.lines);
    let clues = Clues { sql, request: constant.to_owned() };
    assert_eq!(notes.advice("{}", &clues, |_| true).suggested, ["svc"]);
}

#[test]
fn every_replaced_name_is_listed() {
    let names: Vec<String> = (10..40).map(|at| format!("field_{at}")).collect();
    let body: serde_json::Map<String, Value> =
        names.iter().map(|name| (name.clone(), json!("PlantedText"))).collect();
    let capture = json_reply(&body.into());
    let (_, notes) = scrub_with_notes(&capture, &[], &[], &Keep::default()).unwrap();
    assert_eq!(notes.replaced(), names);
    let lines = notes.advice("{}", &Clues::default(), |_| true).lines.join("\n");
    assert!(names.iter().all(|name| lines.contains(name)), "{lines}");
}
