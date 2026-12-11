//! `reproit init --check` prints the bucket lifecycle rule of a cloud sink.
//! `init` writes no `[sink] kind`, so trial 12 added the sink later and saw no
//! rule, though the README said init prints it.

use std::path::Path;
use std::process::Command;

use reproit_engine::redact;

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
        .env_remove("REPROIT_REDACT_KEY")
        .env_remove("REPROIT_REDACT_KEY_FILE");
    // The user config folder of each OS, so a test writes no key file of
    // the person who runs it.
    let home = dir.path().join("home");
    for name in ["HOME", "XDG_CONFIG_HOME", "APPDATA"] {
        command.env(name, &home);
    }
    command.envs(env.iter().copied()).output().unwrap()
}

/// The key file that init names in its JSON report, and its text.
fn key_file(report: &serde_json::Value) -> (std::path::PathBuf, String) {
    let path = std::path::PathBuf::from(report["key_file"].as_str().unwrap());
    let text = std::fs::read_to_string(&path).unwrap();
    (path, text)
}

/// The mask key file that init names in its JSON report, and its text.
fn mask_key_file(report: &serde_json::Value) -> (std::path::PathBuf, String) {
    let path = std::path::PathBuf::from(report["redact_key_file"].as_str().unwrap());
    let text = std::fs::read_to_string(&path).unwrap();
    (path, text)
}

/// `init --sink --yes` asks nothing. It writes the sink and the public key,
/// runs the check, and names the file of the one server secret. No secret is
/// saved in the project or printed (trial 23).
#[test]
fn init_writes_the_sink_and_keys_and_names_the_server_secret_file() {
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
    assert!(report.get("server_secret").is_none(), "{report}");
    let (mask_path, mask_key) = mask_key_file(&report);
    let mask_key = mask_key.as_str();
    assert!(mask_key.len() == 64 && mask_key.bytes().all(|b| b.is_ascii_hexdigit()));
    // Trial 19: init printed the private key. It is only in the key file.
    let (path, private_key) = key_file(&report);
    let private_key = private_key.trim();
    assert!(
        private_key.starts_with("AGE-SECRET-KEY-PQ-1"),
        "{private_key}"
    );
    assert!(report.get("private_key").is_none(), "{report}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        !stdout.contains("AGE-SECRET-KEY") && !stdout.contains(mask_key),
        "{stdout}"
    );
    assert_eq!(mask_path, path.with_extension("redact-key"));
    assert!(
        path.starts_with(dir.path().join("home")),
        "{}",
        path.display()
    );
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        assert!(!text.contains(private_key) && !text.contains(mask_key));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&mask_path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
    // Windows: one protected entry, for this user, on each file and the folder.
    #[cfg(windows)]
    for private in [&path, &mask_path, &path.parent().unwrap().to_owned()] {
        let output = Command::new("icacls").arg(private).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let entries = text.lines().filter(|line| line.contains(":(")).count();
        assert_eq!(entries, 1, "{text}");
        assert!(!text.contains("(I)"), "{text}");
    }

    // A second run keeps the keys, so it makes no new secret. It names the
    // mask key file again, so a script that reads its output finds it.
    let again = init(&dir, &["--sink", "store"], &[]);
    let text = String::from_utf8(again.stdout).unwrap();
    assert!(
        !text.contains("REPROIT_REDACT_KEY=") && !text.contains(mask_key),
        "{text}"
    );
    let line = format!("REPROIT_REDACT_KEY_FILE={}", mask_path.display());
    assert_eq!(text.lines().last(), Some(line.as_str()), "{text}");
    assert_eq!(std::fs::read_to_string(&mask_path).unwrap(), mask_key);
    let other = init(&dir, &["--sink", "elsewhere"], &[]);
    assert!(!other.status.success(), "a second sink URL is refused");
}

/// The Stranger check: `REPROIT_PRIVATE_KEY` still held the key of another
/// project, and the sink test of a new init failed to open its test object.
/// The new key pair is the one to test.
#[test]
fn a_new_init_tests_its_new_key_and_not_the_key_of_another_project() {
    let other_dir = fresh();
    let other = init(&other_dir, &["--sink", "store", "--json"], &[]);
    let other: serde_json::Value = serde_json::from_slice(&other.stdout).unwrap();
    let other_key = key_file(&other).1.trim().to_owned();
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

/// In text mode the last line names the server secret file, never the
/// secret. A lifecycle rule that cannot be set is printed with the error, and
/// init goes on.
#[test]
fn init_prints_the_rule_it_cannot_set_and_ends_with_the_secret_file() {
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
    let mask_file = last
        .strip_prefix("REPROIT_REDACT_KEY_FILE=")
        .unwrap_or_default();
    let mask_key = std::fs::read_to_string(mask_file).unwrap();
    assert!(
        !text.contains("REPROIT_REDACT_KEY=") && !text.contains(&mask_key),
        "{text}"
    );
    let set = format!("gh secret set REPROIT_REDACT_KEY < '{mask_file}'");
    assert!(text.contains(&set), "{text}");
    // The text names the key file and the CI step, never the key.
    assert!(!text.contains("AGE-SECRET-KEY"), "{text}");
    let home = dir.path().join("home");
    let file = text.lines().find(|line| {
        Path::new(line).starts_with(&home)
            && Path::new(line).extension().is_some_and(|ext| ext == "key")
    });
    let file = file.unwrap_or_else(|| panic!("no key file path: {text}"));
    assert!(Path::new(file).is_file(), "{text}");
    assert!(
        text.contains(&format!("gh secret set REPROIT_PRIVATE_KEY < '{file}'")),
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
    let text = String::from_utf8(rotate.stdout).unwrap();
    assert!(!text.contains("AGE-SECRET-KEY"), "{text}");
}

/// `--rotate-key --json` names the new key file and the old one it removed.
/// The new file holds the new key first, then the old key.
#[test]
fn rotate_key_moves_the_keys_to_a_new_key_file() {
    let dir = fresh();
    let first = init(&dir, &["--sink", "store", "--json"], &[]);
    let first: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let ((old_path, old_keys), (old_mask, mask_key)) = (key_file(&first), mask_key_file(&first));
    let rotate = init(&dir, &["--rotate-key", "--json"], &[]);
    assert!(rotate.status.success(), "{rotate:?}");
    let report: serde_json::Value = serde_json::from_slice(&rotate.stdout).unwrap();
    let (new_path, new_keys) = key_file(&report);
    assert_eq!(report["removed"].as_str(), old_path.to_str(), "{report}");
    assert!(!old_path.exists() && new_path != old_path);
    let keys: Vec<&str> = new_keys.split_whitespace().collect();
    assert_eq!((keys.len(), keys[1]), (2, old_keys.trim()), "{new_keys}");
    assert!(!String::from_utf8_lossy(&rotate.stdout).contains("AGE-SECRET-KEY"));
    // The mask key stays, and its file moves beside the new key file.
    let (new_mask, new_mask_key) = mask_key_file(&report);
    assert_eq!(
        (new_mask_key, new_mask.clone()),
        (mask_key.clone(), new_path.with_extension("redact-key"))
    );
    assert!(!old_mask.exists());
    // Regression (trial 24): the mask of a subject from before the rotation is
    // the mask after it, so `remove --subject` finds the old captures.
    let subject = |key: &str| {
        let key = redact::checked_key(key.as_bytes()).unwrap();
        let redactor =
            redact::Redactor::with_key(reproit_record::config::Redact::default(), Some(key));
        redactor.mask(&redact::subject_form(" Alice@Corp.io "))
    };
    assert_eq!(
        subject(&std::fs::read_to_string(&new_mask).unwrap()),
        subject(&mask_key)
    );
    let again = init(&dir, &["--sink", "store", "--json"], &[]);
    let again: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(
        again["redact_key_file"].as_str(),
        new_mask.to_str(),
        "{again}"
    );
    // The name is the project folder and 12 hex digits of the public key.
    let name = new_path.file_name().unwrap().to_str().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let folder = folder.file_name().unwrap().to_str().unwrap().to_owned();
    let hash = name.strip_prefix(&format!("{}-", folder.trim_start_matches('.')));
    let hash = hash
        .and_then(|rest| rest.strip_suffix(".key"))
        .unwrap_or_default();
    assert!(
        hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "{name}"
    );
}

/// Decision 222 (trial 17): without a valid `REPROIT_REDACT_KEY` the SDK does
/// not record, so `init --check` fails and says what to fix. A valid key passes.
#[test]
fn init_check_fails_without_a_valid_mask_key() {
    let dir = fresh();
    assert!(init(&dir, &["--sink", "store"], &[]).status.success());
    let fix = "Set it to a random secret of 32 or more bytes, for example from \
               `openssl rand -hex 32`, or set REPROIT_REDACT_KEY_FILE to the mask key file \
               of `reproit init`";
    let short = "k".repeat(31);
    let short_file = dir.path().join("short-key");
    std::fs::write(&short_file, &short).unwrap();
    let short_file = short_file.to_str().unwrap();
    let short_problem = format!("REPROIT_REDACT_KEY_FILE {short_file} has 31 bytes, below 32");
    let both = "REPROIT_REDACT_KEY and REPROIT_REDACT_KEY_FILE are both set";
    let cases = [
        (None, "REPROIT_REDACT_KEY is not set"),
        (Some(""), "REPROIT_REDACT_KEY is empty"),
        (
            Some(short.as_str()),
            "REPROIT_REDACT_KEY has 31 bytes, below 32",
        ),
    ];
    let file_cases = [
        (
            vec![("REPROIT_REDACT_KEY_FILE", short_file)],
            short_problem.as_str(),
        ),
        (
            vec![
                ("REPROIT_REDACT_KEY_FILE", short_file),
                ("REPROIT_REDACT_KEY", ""),
            ],
            both,
        ),
    ];
    let cases = cases.into_iter().map(|(key, problem)| {
        let env: Vec<_> = key
            .map(|key| ("REPROIT_REDACT_KEY", key))
            .into_iter()
            .collect();
        (env, problem)
    });
    for (env, problem) in cases.chain(file_cases) {
        let key = &env;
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
    // The key in the environment, and the mask key file that init wrote.
    let again = init(&dir, &["--json"], &[]);
    let again: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    let file = again["redact_key_file"].as_str().unwrap();
    let valid = [
        ("REPROIT_REDACT_KEY", "0123456789abcdef0123456789abcdef"),
        ("REPROIT_REDACT_KEY_FILE", file),
    ];
    for valid in valid {
        let output = init(&dir, &["--check", "--json"], &[valid]);
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            report["mask_key"]["error"].is_null() && report["ok"] == true,
            "{report}"
        );
    }
}

/// Trial 23: `init` printed the mask key, and the README kept it in a log.
/// No init command prints a private key or the mask key, in text or JSON.
#[test]
fn no_init_command_prints_a_secret() {
    let dir = fresh();
    let mut outputs = vec![init(&dir, &["--sink", "store", "--json"], &[])];
    let report: serde_json::Value = serde_json::from_slice(&outputs[0].stdout).unwrap();
    let (mask_file, mask_key) = mask_key_file(&report);
    let mut secrets = vec![mask_key, key_file(&report).1.trim().to_owned()];
    let env = [("REPROIT_REDACT_KEY_FILE", mask_file.to_str().unwrap())];
    for args in [
        &[][..],
        &["--json"],
        &["--check"],
        &["--check", "--json"],
        &["--rotate-key"],
    ] {
        outputs.push(init(&dir, args, &env));
    }
    let rotate = init(&dir, &["--rotate-key", "--json"], &env);
    let report: serde_json::Value = serde_json::from_slice(&rotate.stdout).unwrap();
    secrets.extend(key_file(&report).1.split_whitespace().map(str::to_owned));
    outputs.push(rotate);
    assert_eq!(secrets.len(), 5, "the mask key and four private keys");
    for output in &outputs {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{text}");
        }
        assert!(!text.contains("AGE-SECRET-KEY") && !text.contains("REPROIT_REDACT_KEY="));
    }
}

/// A credential that a user puts in `reproit.toml` by mistake, in a sink URL
/// or in an unknown field, never shows in an error: errors go to CI logs.
#[test]
fn config_errors_never_show_a_credential() {
    let secret = "s3cr3t-Value-9";
    let configs = [
        format!("[sink]\nurl = \"s3://AKIAEXAMPLE:{secret}@caps/app\"\n"),
        format!("[sink]\nurl = \"azure://acct/caps?sv=1&sig={secret}\"\n"),
        format!("[sink]\nurl = \"s3://caps/app\"\nsecret_access_key = \"{secret}\"\n"),
        format!("[sink]\nurl = \"s3://caps/app\"\npassword = \"{secret}\n"),
    ];
    for config in configs {
        let dir = project(&config);
        let check = init(&dir, &["--check"], &[]);
        let sink = init(&dir, &["--sink", "s3://other/app"], &[]);
        let bugs = Command::new(env!("CARGO_BIN_EXE_reproit"))
            .arg("bugs")
            .current_dir(dir.path())
            .output()
            .unwrap();
        for output in [check, sink, bugs] {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!output.status.success(), "{config}: {text}");
            assert!(!text.contains(secret), "{config}: {text}");
        }
    }
}
