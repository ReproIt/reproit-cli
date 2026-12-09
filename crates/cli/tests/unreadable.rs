//! Trial 31 (decision 302): one capture in the sink that cannot be read
//! stopped `bugs`, `reproit <id>`, and `remove` for the whole project. Now `bugs`
//! lists the others and names it with the command that deletes it, `reproit <id>` of
//! it gives the reason, `remove` deletes it, and `reproit <id>` of another works.
//! The S3 case runs when `REPROIT_TEST_S3_ENDPOINT` names a `MinIO`, as
//! `examples/sinks-test.sh` sets it.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use reproit_engine::sink::Store;
use reproit_record::config::Config;
use serde_json::{Value, json};

/// The ID of the capture that trial 31 could not read.
const BAD: &str = "f-1796718261473-0d191b131";

static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// The first kept check of the todo-axum example whose ID starts with `tag`.
/// The failure and the success of `GET /stats` give `reproit <id> --no-replay` a diff.
fn example(tag: &str) -> Value {
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo-axum/reproit/kept");
    let mut paths: Vec<_> = (std::fs::read_dir(kept).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(tag))
        .collect();
    paths.sort();
    serde_json::from_slice(&std::fs::read(&paths[0]).unwrap()).unwrap()
}

/// The shape that trial 31 stored: a target body kept as a digest only, in
/// a capture that says it is complete.
fn trial_31() -> Value {
    let mut capture = example("f-");
    capture["id"] = json!(BAD);
    capture["target"]["input"]["body"] = json!({"encoding": "digest",
        "digest": format!("sha256:{}", "0".repeat(64)), "size": 1_048_576});
    capture["replayability"] = json!({"state": "complete"});
    capture
}

fn put(store: &Store, capture: &Value) {
    let seal = reproit_engine::sink::seal::Seal::parse(&KEYS.0).unwrap();
    let sealed = seal.seal(&serde_json::to_vec(capture).unwrap()).unwrap();
    let key = format!("captures/{}.json", capture["id"].as_str().unwrap());
    store.put(&key, &sealed).unwrap();
}

fn reproit(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env("REPROIT_PRIVATE_KEY", &KEYS.1)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A project with `sink` in its `reproit.toml`, and its store.
fn project(sink: &str) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("reproit.toml");
    std::fs::write(&toml, format!("[app]\nstart = \"true\"\n{sink}")).unwrap();
    let config = Config::load(&toml).unwrap();
    let store = Store::open(config.sink.as_ref(), dir.path()).unwrap();
    (dir, store)
}

fn one_bad_capture_stops_no_command(dir: &Path, store: &Store) {
    let (failure, success) = (example("f-1796567316845"), example("s-1796567316689"));
    for capture in [&failure, &success, &trial_31()] {
        put(store, capture);
    }
    let failure = failure["id"].as_str().unwrap();
    let reason = "capture is not valid: target body is stored as a digest only, so capture \
                  is incomplete";
    let line = format!(
        "error: capture {BAD} cannot be read: {reason}. To delete it, run `reproit remove {BAD}`\n"
    );

    let listed = reproit(dir, &["--json", "bugs", "--captures"]);
    assert_eq!(listed.status.code(), Some(2), "{listed:?}");
    assert_eq!(text(&listed.stderr), line);
    let rows: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    let mut ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    assert_eq!(ids, [failure, success["id"].as_str().unwrap()]);
    let groups = reproit(dir, &["bugs"]);
    assert_eq!(groups.status.code(), Some(2), "{groups:?}");
    assert!(text(&groups.stdout).contains("1 bugs"), "{groups:?}");
    assert_eq!(text(&groups.stderr), line);

    let replayed_bad = reproit(dir, &["--no-replay", BAD]);
    assert_eq!(replayed_bad.status.code(), Some(2), "{replayed_bad:?}");
    assert_eq!(text(&replayed_bad.stderr), line);
    let replayed = reproit(dir, &["--no-replay", failure]);
    assert!(replayed.status.success(), "{replayed:?}");
    assert!(
        text(&replayed.stdout).contains(&format!("failures:  {failure}")),
        "{replayed:?}"
    );

    let removed = reproit(dir, &["remove", BAD]);
    assert!(removed.status.success(), "{removed:?}");
    assert_eq!(store.get(&format!("captures/{BAD}.json")).unwrap(), None);
    let listed = reproit(dir, &["bugs", "--captures"]);
    assert!(listed.status.success(), "{listed:?}");
    assert!(listed.stderr.is_empty(), "{listed:?}");
    assert!(text(&listed.stdout).contains("2 captures"), "{listed:?}");
}

#[test]
fn one_bad_capture_in_a_dir_sink_stops_no_command() {
    let (dir, store) = project("");
    one_bad_capture_stops_no_command(dir.path(), &store);
}

#[test]
fn one_bad_capture_in_an_s3_sink_stops_no_command() {
    let Some(endpoint) = std::env::var("REPROIT_TEST_S3_ENDPOINT")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: REPROIT_TEST_S3_ENDPOINT is not set. Run examples/sinks-test.sh.");
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sink =
        format!("[sink]\nurl = \"s3://captures/unreadable-{nanos}\"\nendpoint = \"{endpoint}\"\n");
    let (dir, store) = project(&sink);
    one_bad_capture_stops_no_command(dir.path(), &store);
    for key in store.list("captures/").unwrap() {
        store.delete(&key).unwrap();
    }
}

/// A kept check that cannot be read gets its line, and the others run.
#[test]
fn one_bad_kept_check_stops_no_other_check() {
    let (dir, _) = project("");
    let kept = dir.path().join("reproit/kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join(format!("{BAD}.json")), b"{\"format\": 2,").unwrap();
    let checked = reproit(dir.path(), &["--json", "check"]);
    assert_eq!(checked.status.code(), Some(2), "{checked:?}");
    let stderr = text(&checked.stderr);
    let start = format!("error: kept check {BAD} cannot be read: capture is not valid JSON");
    assert!(stderr.starts_with(&start), "{stderr}");
    let remove = format!("To delete it, run `reproit remove {BAD} --reason <why>`");
    assert!(stderr.contains(&remove), "{stderr}");
    let results: Vec<Value> = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(results[0]["id"], BAD, "{results:?}");
}
