//! `reproit diff` on stored captures of the todo-axum example: the `GET
//! /stats` failure got `archived: true` where the success got `false`.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const FAILURE: &str = "f-1796076711728-21bd3b8ba0";
const SUCCESS: &str = "s-1796076711628-1884fe3df7";
const NO_SUCCESS: &str = "f-1796076711803-236791680f";
const ARCHIVED: &str = "effect database SELECT done, archived FROM todos WHERE user_id = $1: \
                        $.ok.rows[0].archived";

fn project() -> tempfile::TempDir {
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo-axum/reproit/kept");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("reproit.toml"), "[app]\nstart = \"true\"\n").unwrap();
    let captures = dir.path().join(".reproit/captures");
    std::fs::create_dir_all(&captures).unwrap();
    for id in [FAILURE, SUCCESS, NO_SUCCESS] {
        let name = format!("{id}.json");
        std::fs::copy(kept.join(&name), captures.join(&name)).unwrap();
    }
    dir
}

fn diff(project: &tempfile::TempDir, target: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reproit"));
    command
        .args(["--json", "diff", target])
        .current_dir(project.path());
    command.output().unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn a_failure_prefix_diffs_against_the_success_of_its_route() {
    let project = project();
    let diff = json(&diff(&project, &FAILURE[..16]));
    assert_eq!(diff["failures"], serde_json::json!([FAILURE]));
    assert_eq!(diff["successes"], serde_json::json!([SUCCESS]));
    let differences = diff["differences"].as_array().unwrap();
    let archived = differences.iter().find(|d| d["field"] == ARCHIVED).unwrap();
    assert_eq!(
        (&archived["failure"], &archived["success"]),
        (&Value::Bool(true), &Value::Bool(false))
    );
}

#[test]
fn an_error_identity_diffs_all_its_failures() {
    let project = project();
    let bytes = std::fs::read(
        project
            .path()
            .join(format!(".reproit/captures/{FAILURE}.json")),
    );
    let capture = reproit_record::decode_capture(&bytes.unwrap()).unwrap();
    let identity = capture.target.outcome.error.unwrap().key();
    let diff = json(&diff(&project, &identity));
    let differences = diff["differences"].as_array().unwrap();
    assert!(differences.iter().any(|d| d["field"] == ARCHIVED), "{diff}");
}

#[test]
fn bad_targets_are_clear_errors() {
    let project = project();
    for (target, message) in [
        (
            NO_SUCCESS,
            "no stored success of route POST /todos/undo-archive",
        ),
        ("../x", "invalid capture id"),
        ("0123456789abcdef", "no stored failure has error identity"),
    ] {
        let output = diff(&project, target);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }
}
