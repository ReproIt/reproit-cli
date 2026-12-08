//! The capture format (decision 223): a kept check or a capture of a newer
//! format gives the upgrade error on each read path, and one with no format
//! is invalid.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

const ID: &str = "f-1796411025681-216052da79";

/// A failure kept check of the todo-axum example, under the id `ID`, with
/// `edit` applied. Any one serves: the examples are written again with each
/// format change.
fn capture(edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Vec<u8> {
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo-axum/reproit/kept");
    let mut paths: Vec<_> = (std::fs::read_dir(kept).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("f-")
        })
        .collect();
    paths.sort();
    let mut value: Value = serde_json::from_slice(&std::fs::read(&paths[0]).unwrap()).unwrap();
    value["id"] = json!(ID);
    edit(value.as_object_mut().unwrap());
    serde_json::to_vec_pretty(&value).unwrap()
}

/// Format 3, with a field and a label that this build does not know.
fn newer(capture: &mut serde_json::Map<String, Value>) {
    capture.insert("format".into(), json!(3));
    capture.insert("a_field_of_format_3".into(), json!({"x": 1}));
    capture.insert("label".into(), json!("a label of format 3"));
}

static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("reproit.toml"), "[app]\nstart = \"true\"\n").unwrap();
    dir
}

fn with_kept(bytes: &[u8]) -> tempfile::TempDir {
    let dir = project();
    let kept = dir.path().join("reproit/kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join(format!("{ID}.json")), bytes).unwrap();
    dir
}

fn with_stored(bytes: &[u8]) -> tempfile::TempDir {
    let dir = project();
    let captures = dir.path().join(".reproit/captures");
    std::fs::create_dir_all(&captures).unwrap();
    let seal = reproit_engine::sink::seal::Seal::parse(&KEYS.0).unwrap();
    std::fs::write(
        captures.join(format!("{ID}.json")),
        seal.seal(bytes).unwrap(),
    )
    .unwrap();
    dir
}

fn reproit(dir: &tempfile::TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir.path())
        .env("REPROIT_PRIVATE_KEY", &KEYS.1)
        .output()
        .unwrap()
}

fn error(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// The upgrade error of a newer capture or kept check, with the command that
/// deletes it (decision 302).
fn upgrade(what: &str, remove: &str) -> String {
    format!(
        "error: {what} {ID} cannot be read: it has format 3, but this reproit reads format 2. \
         Upgrade the reproit CLI. To delete it, run `reproit remove {ID}{remove}`\n"
    )
}

#[test]
fn a_newer_kept_check_gives_the_upgrade_error() {
    let dir = with_kept(&capture(newer));
    let expected = upgrade("kept check", " --reason <why>");
    for args in [
        &["check", ID][..],
        &["check"],
        &["keep", ID],
        &["fix", "--no-replay", ID],
    ] {
        assert_eq!(error(&reproit(&dir, args)), expected, "reproit {args:?}");
    }
}

#[test]
fn a_newer_capture_gives_the_upgrade_error() {
    let dir = with_stored(&capture(newer));
    let expected = upgrade("capture", "");
    for args in [
        &["fix", "--no-replay", ID][..],
        &["keep", ID],
        &["check", ID],
        &["bugs"],
    ] {
        assert_eq!(error(&reproit(&dir, args)), expected, "reproit {args:?}");
    }
    // `remove` deletes a capture by its ID, also one it cannot read.
    assert!(reproit(&dir, &["remove", ID]).status.success());
    assert!(
        !dir.path()
            .join(format!(".reproit/captures/{ID}.json"))
            .exists()
    );
}

#[test]
fn a_kept_check_without_format_is_invalid() {
    let dir = with_kept(&capture(|capture| {
        capture.remove("format");
    }));
    let expected = format!(
        "error: kept check {ID} cannot be read: capture is not valid: it has no format field. \
         To delete it, run `reproit remove {ID} --reason <why>`\n"
    );
    assert_eq!(error(&reproit(&dir, &["check", ID])), expected);
}

#[test]
fn a_format_one_capture_reads() {
    let dir = with_stored(&capture(|_| {}));
    let output = reproit(&dir, &["--json", "bugs"]);
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains(ID), "{report}");
}
