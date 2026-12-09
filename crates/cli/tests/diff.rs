//! `reproit <id> --no-replay` on stored captures of the todo-axum example: the `GET
//! /stats` failure got `archived: true` where the success got `false`.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::LazyLock;

use serde_json::Value;

/// The kept checks are recorded again by each acceptance run, so they are
/// found by route and label, not by ID: `[failure, success, no_success]`.
static IDS: LazyLock<[String; 3]> = LazyLock::new(|| {
    let mut found: [Option<String>; 3] = Default::default();
    for entry in std::fs::read_dir(kept()).unwrap() {
        let capture: Value =
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap();
        let slot = match (
            capture["label"].as_str(),
            capture["target"]["name"].as_str(),
        ) {
            (Some("failure"), Some("GET /stats")) => 0,
            (Some("success"), Some("GET /stats")) => 1,
            (Some("failure"), Some("POST /todos/undo-archive")) => 2,
            _ => continue,
        };
        found[slot] = capture["id"].as_str().map(str::to_owned);
    }
    found.map(|id| id.expect("a kept check of the example is missing"))
});

fn kept() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo-axum/reproit/kept")
}
const ARCHIVED: &str = "effect database SELECT done, archived FROM todos WHERE user_id = $1: \
                        $.ok.rows[0].archived";

/// A key pair made at run time, so no private key is committed.
static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// The kept checks as sealed captures in the local store, as the SDK writes them.
fn project() -> tempfile::TempDir {
    let kept = kept();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("reproit.toml"), "[app]\nstart = \"true\"\n").unwrap();
    let captures = dir.path().join(".reproit/captures");
    std::fs::create_dir_all(&captures).unwrap();
    for id in IDS.iter() {
        let name = format!("{id}.json");
        let seal = reproit_engine::sink::seal::Seal::parse(&KEYS.0).unwrap();
        let sealed = seal
            .seal(&std::fs::read(kept.join(&name)).unwrap())
            .unwrap();
        std::fs::write(captures.join(&name), sealed).unwrap();
    }
    dir
}

fn diff(project: &tempfile::TempDir, target: &str) -> Output {
    diff_with(project, target, Some(&KEYS.1))
}

fn diff_with(project: &tempfile::TempDir, target: &str, key: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reproit"));
    command
        .args(["--json", "--no-replay", target])
        .current_dir(project.path())
        .env_remove("REPROIT_PRIVATE_KEY");
    in_home(&mut command, project);
    if let Some(key) = key {
        command.env("REPROIT_PRIVATE_KEY", key);
    }
    command.output().unwrap()
}

/// Points the user config folder of each OS into the project, so a test reads
/// and writes no key file of the person who runs it.
fn in_home(command: &mut Command, project: &tempfile::TempDir) {
    for name in ["HOME", "XDG_CONFIG_HOME", "APPDATA"] {
        command.env(name, project.path().join("home"));
    }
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
    let diff = json(&diff(&project, &IDS[0][..16]));
    assert_eq!(diff["failures"], serde_json::json!([IDS[0]]));
    assert_eq!(diff["successes"], serde_json::json!([IDS[1]]));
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
    let bytes = std::fs::read(kept().join(format!("{}.json", IDS[0])));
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
            IDS[2].as_str(),
            "no stored success of route POST /todos/undo-archive",
        ),
        ("../x", "is not a command or a capture ID"),
        ("0123456789abcdef", "no stored failure has error identity"),
    ] {
        let output = diff(&project, target);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }
}

#[test]
fn sealed_captures_need_the_matching_private_key() {
    let project = project();
    let stderr = |output: Output| {
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let missing = stderr(diff_with(&project, &IDS[0], None));
    assert!(
        missing.contains("REPROIT_PRIVATE_KEY is not set"),
        "{missing}"
    );
    let other = reproit_engine::sink::seal::generate().1;
    let wrong = stderr(diff_with(&project, &IDS[0], Some(&other)));
    assert!(
        wrong.contains("The key must match [sink] public_key"),
        "{wrong}"
    );
}

/// `init --rotate-key`: new captures are sealed to the new key, and an old
/// capture opens while `REPROIT_PRIVATE_KEY` still holds the old key.
#[test]
fn an_old_capture_opens_after_the_key_rotates() {
    let project = project();
    let config = project.path().join("reproit.toml");
    let sink = format!(
        "[app]\nstart = \"true\"\n\n[sink]\npublic_key = \"{}\"\n",
        KEYS.0
    );
    std::fs::write(&config, sink).unwrap();
    // A project from before key files: the old key is in the environment.
    let mut rotate = Command::new(env!("CARGO_BIN_EXE_reproit"));
    in_home(&mut rotate, &project);
    let rotate = rotate
        .args(["--json", "init", "--rotate-key"])
        .current_dir(project.path())
        .env("REPROIT_PRIVATE_KEY", &KEYS.1)
        .output()
        .unwrap();
    let file = json(&rotate)["key_file"].as_str().unwrap().to_owned();
    let keys = std::fs::read_to_string(file).unwrap();
    let new = keys.split_whitespace().next().unwrap().to_owned();
    assert_eq!(keys, format!("{new}\n{}\n", KEYS.1));
    // Without REPROIT_PRIVATE_KEY the CLI opens the old capture with the file.
    json(&diff_with(&project, &IDS[0][..16], None));
    let config = reproit_record::config::Config::load(&config).unwrap();
    let public = config.sink.unwrap().public_key.unwrap();
    assert_ne!(public, KEYS.0);
    let sealed = reproit_engine::sink::seal::Seal::parse(&public).unwrap();
    let sealed = sealed.seal(b"{}").unwrap();
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&new)).unwrap();
    assert_eq!(opener.open(&sealed).unwrap(), b"{}");

    let both = format!("{new}\n{}", KEYS.1);
    json(&diff_with(&project, &IDS[0][..16], Some(&both)));
    let only_new = diff_with(&project, &IDS[0][..16], Some(&new));
    let stderr = String::from_utf8(only_new.stderr).unwrap();
    assert!(
        stderr.contains("cannot open it with REPROIT_PRIVATE_KEY"),
        "{stderr}"
    );
    let bad = diff_with(&project, &IDS[0][..16], Some(&format!("{} x", KEYS.1)));
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(
        stderr.contains("REPROIT_PRIVATE_KEY: key 2 of 2 is not"),
        "{stderr}"
    );
}
