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
    let s3 = "[sink]\nkind = \"s3\"\nurl = \"s3://caps/app\"\nendpoint = \"http://127.0.0.1:9\"\n";
    let report = check(&project(s3));
    let apply = report["lifecycle"]["apply"].as_str().unwrap_or_default();
    assert!(apply.contains("--bucket caps"), "{report}");
    let rules = &report["lifecycle"]["rule"]["Rules"];
    assert_eq!(rules[0]["Filter"]["Prefix"], "app/captures/", "{report}");

    let local = check(&project("[sink]\nkind = \"dir\"\nurl = \"store\"\n"));
    assert!(
        local["lifecycle"].is_null(),
        "a dir sink uses `reproit prune`"
    );
}
