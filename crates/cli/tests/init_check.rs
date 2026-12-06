//! `reproit init --check` prints the bucket lifecycle rule of a cloud sink.
//! `init` writes no `[sink] kind`, so trial 12 added the sink later and saw no
//! rule, though the README said init prints it.

use std::process::Command;

fn project(sink: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    write("package.json", r#"{"name":"app","version":"1.0.0"}"#);
    let lock = r#"{"name":"app","version":"1.0.0","lockfileVersion":3,
        "packages":{"":{"name":"app","version":"1.0.0"}}}"#;
    write("package-lock.json", lock);
    write(
        "reproit.toml",
        &format!("[app]\nstart = \"node a.js\"\n\n{sink}"),
    );
    dir
}

fn check(dir: &tempfile::TempDir) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(["init", "--check", "--json", "--dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn init_check_prints_the_lifecycle_rule_of_a_cloud_sink() {
    // A closed port: the sink steps fail fast, and the rule still prints.
    let s3 = "[sink]\nurl = \"s3://caps/app\"\nendpoint = \"http://127.0.0.1:9\"\n";
    let report = check(&project(s3));
    let apply = report["lifecycle"]["apply"].as_str().unwrap_or_default();
    assert!(apply.contains("--bucket caps"), "{report}");
    let rules = &report["lifecycle"]["rule"]["Rules"];
    assert_eq!(rules[0]["Filter"]["Prefix"], "app/captures/", "{report}");

    let local = check(&project("[sink]\nurl = \"store\"\n"));
    assert!(
        local["lifecycle"].is_null(),
        "a dir sink uses `reproit prune`"
    );
}

/// A Node.js project with a lockfile and no reproit.toml.
fn fresh() -> tempfile::TempDir {
    let dir = project("");
    std::fs::remove_file(dir.path().join("reproit.toml")).unwrap();
    dir
}

fn init(dir: &tempfile::TempDir, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reproit"));
    command
        .args(["init", "--yes", "--dir"])
        .arg(dir.path())
        .args(args);
    command
        .env_remove("AWS_ENDPOINT_URL")
        .env_remove("REPROIT_PRIVATE_KEY")
        .env_remove("REPROIT_REDACT_KEY");
    command.envs(env.iter().copied()).output().unwrap()
}

/// `init --sink --yes` asks nothing. It writes the sink and the public key,
/// runs the check, and ends with the one server secret. No secret is saved
/// in the project.
#[test]
fn init_writes_the_sink_and_keys_and_prints_one_server_secret() {
    let dir = fresh();
    let output = init(&dir, &["--sink", "store", "--json"], &[]);
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let config = std::fs::read_to_string(dir.path().join("reproit.toml")).unwrap();
    assert!(
        config.contains("[sink]\npublic_key = \"age1pq1"),
        "{config}"
    );
    assert!(config.contains("url = \"store\"\n"), "{config}");
    let steps = report["check"]["steps"].as_array().unwrap();
    assert!(steps.iter().all(|step| step["error"].is_null()), "{report}");
    let names: Vec<&str> = steps
        .iter()
        .filter_map(|step| step["step"].as_str())
        .collect();
    let all = ["write", "read", "list", "delete", "seal", "unseal"];
    assert_eq!(
        names, all,
        "init opens the test object with its new key: {report}"
    );
    assert_eq!(report["server_secret"]["name"], "REPROIT_REDACT_KEY");
    let mask_key = report["server_secret"]["value"].as_str().unwrap();
    assert!(mask_key.len() == 64 && mask_key.bytes().all(|b| b.is_ascii_hexdigit()));
    let private_key = report["private_key"].as_str().unwrap();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        assert!(!text.contains(private_key) && !text.contains(mask_key));
    }

    // A second run keeps the keys, so it prints no new secret.
    let again = init(&dir, &["--sink", "store"], &[]);
    let text = String::from_utf8(again.stdout).unwrap();
    assert!(!text.contains("REPROIT_REDACT_KEY="), "{text}");
    let other = init(&dir, &["--sink", "elsewhere"], &[]);
    assert!(!other.status.success(), "a second sink URL is refused");
}

/// The Stranger check: `REPROIT_PRIVATE_KEY` still held the key of another
/// project, and the sink test of a new init failed to open its test object.
/// The new key pair is the one to test.
#[test]
fn a_new_init_tests_its_new_key_and_not_the_key_of_another_project() {
    let other = init(&fresh(), &["--sink", "store", "--json"], &[]);
    let other: serde_json::Value = serde_json::from_slice(&other.stdout).unwrap();
    let other_key = other["private_key"].as_str().unwrap().to_owned();
    let dir = fresh();
    let env = [("REPROIT_PRIVATE_KEY", other_key.as_str())];
    let output = init(&dir, &["--sink", "store", "--json"], &env);
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let steps = report["check"]["steps"].as_array().unwrap();
    let unseal = steps.iter().find(|step| step["step"] == "unseal").unwrap();
    assert!(unseal["error"].is_null(), "{report}");
    // `--check` has no new key: the key in the environment must match.
    let check = init(&dir, &["--check", "--json"], &env);
    assert!(!check.status.success(), "{check:?}");
}

/// In text mode the last line is the server secret. A lifecycle rule that
/// cannot be set is printed with the error, and init goes on.
#[test]
fn init_prints_the_rule_it_cannot_set_and_ends_with_the_secret() {
    let dir = fresh();
    let env = [
        ("AWS_ENDPOINT_URL_S3", "http://127.0.0.1:9"),
        ("AWS_ACCESS_KEY_ID", "KEY"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
    ];
    let output = init(&dir, &["--sink", "s3://caps/app"], &env);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "the sink check fails: {text}"
    );
    assert!(text.contains("\"Prefix\": \"app/captures/\""), "{text}");
    assert!(
        text.contains("init could not set this rule: S3 GET lifecycle"),
        "{text}"
    );
    let last = text.lines().last().unwrap_or_default();
    assert!(
        last.starts_with("REPROIT_REDACT_KEY=") && last.len() == 19 + 64,
        "{text}"
    );
    assert_eq!(text.matches("REPROIT_REDACT_KEY=").count(), 1, "{text}");
    assert!(
        text.contains("export REPROIT_PRIVATE_KEY='AGE-SECRET-KEY-PQ-1"),
        "{text}"
    );
}

/// Regression (trial 15): a second init must keep the keys and every file it
/// wrote, and say how to get a new key pair. Only `--rotate-key` changes the key.
#[test]
fn a_second_init_changes_nothing_and_names_rotate_key() {
    let dir = fresh();
    let package = r#"{"name":"app","version":"1.0.0","main":"server.js",
        "dependencies":{"express":"5"}}"#;
    std::fs::write(dir.path().join("package.json"), package).unwrap();
    std::fs::write(dir.path().join("server.js"), "const app = express();\n").unwrap();
    let files = || -> Vec<(String, Vec<u8>)> {
        let names = ["reproit.toml", ".gitignore", "server.js", "package.json"];
        let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
        names
            .iter()
            .map(|name| ((*name).to_owned(), read(name)))
            .collect()
    };
    let first = init(&dir, &["--sink", "store"], &[]);
    assert!(first.status.success(), "{first:?}");
    let before = files();
    let again = init(&dir, &["--sink", "store"], &[]);
    let text = String::from_utf8(again.stdout).unwrap();
    assert!(again.status.success(), "{text}");
    assert_eq!(files(), before, "a second init changes no file");
    assert!(
        text.contains("The keys exist from an earlier init"),
        "{text}"
    );
    assert!(text.contains("reproit init --rotate-key"), "{text}");
    assert!(!text.contains("REPROIT_PRIVATE_KEY=") && !text.contains("REPROIT_REDACT_KEY="));

    let rotate = init(&dir, &["--rotate-key"], &[]);
    assert!(rotate.status.success(), "{rotate:?}");
    let config = std::fs::read_to_string(dir.path().join("reproit.toml")).unwrap();
    assert_ne!(
        config.as_bytes(),
        before[0].1,
        "--rotate-key writes a new public key"
    );
}

/// Decision 222 (trial 17): without a valid `REPROIT_REDACT_KEY` the SDK does
/// not record, so `init --check` fails and says what to fix. A valid key passes.
#[test]
fn init_check_fails_without_a_valid_mask_key() {
    let dir = fresh();
    assert!(init(&dir, &["--sink", "store"], &[]).status.success());
    let fix = "Set it to a random secret of 32 or more bytes, for example from \
               `openssl rand -hex 32`";
    let short = "k".repeat(31);
    let cases = [
        (None, "REPROIT_REDACT_KEY is not set"),
        (Some(""), "REPROIT_REDACT_KEY is empty"),
        (
            Some(short.as_str()),
            "REPROIT_REDACT_KEY has 31 bytes, below 32",
        ),
    ];
    for (key, problem) in cases {
        let env: Vec<_> = key
            .map(|key| ("REPROIT_REDACT_KEY", key))
            .into_iter()
            .collect();
        let output = init(&dir, &["--check"], &env);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{key:?}: {text}");
        let line = format!("error: record mode stays off: {problem}. {fix}");
        assert!(text.lines().any(|l| l == line), "{key:?}: {text}");
        let output = init(&dir, &["--check", "--json"], &env);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            !output.status.success() && report["ok"] == false,
            "{report}"
        );
        assert_eq!(
            report["mask_key"]["error"],
            line["error: ".len()..],
            "{report}"
        );
    }
    let valid = [("REPROIT_REDACT_KEY", "0123456789abcdef0123456789abcdef")];
    let output = init(&dir, &["--check", "--json"], &valid);
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["mask_key"]["error"].is_null() && report["ok"] == true,
        "{report}"
    );
}
