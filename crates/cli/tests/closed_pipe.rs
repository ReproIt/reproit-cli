//! Trial 52 (decision 324): `reproit bugs | head` panicked when `head`
//! closed the pipe. A reader that closes stdout early has read all it wants,
//! so the command ends with its own exit code and prints no error. Another
//! write error still gives exit code 2.

use std::path::Path;
use std::process::{Command, Stdio};

use reproit_engine::sink::Store;
use reproit_record::config::Config;
use serde_json::Value;

static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// A project with a dir sink that holds the `GET /stats` failure and success
/// of the todo-axum example.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("reproit.toml");
    std::fs::write(&toml, "[app]\nstart = \"true\"\n").unwrap();
    let config = Config::load(&toml).unwrap();
    let store = Store::open(config.sink.as_ref(), dir.path()).unwrap();
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo-axum/reproit/kept");
    let seal = reproit_engine::sink::seal::Seal::parse(&KEYS.0).unwrap();
    for tag in ["f-1796567316845", "s-1796567316689"] {
        let path = std::fs::read_dir(&kept)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.file_name().unwrap().to_string_lossy().starts_with(tag))
            .unwrap();
        let capture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let sealed = seal.seal(&serde_json::to_vec(&capture).unwrap()).unwrap();
        let key = format!("captures/{}.json", capture["id"].as_str().unwrap());
        store.put(&key, &sealed).unwrap();
    }
    dir
}

fn reproit(dir: &Path, args: &[&str], stdout: Stdio) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .env("REPROIT_PRIVATE_KEY", &KEYS.1)
        .stdout(stdout)
        .output()
        .unwrap()
}

#[test]
fn a_closed_stdout_is_a_normal_end() {
    let dir = project();
    for args in [
        &["bugs"][..],
        &["bugs", "--captures"],
        &["--json", "bugs", "--captures"],
    ] {
        // The read end is closed before the command starts, so every write
        // meets a closed pipe, as after `head` has its lines.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = reproit(dir.path(), args, writer.into());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        assert!(stderr.is_empty(), "{args:?}: {stderr}");
    }
}

#[test]
fn an_mcp_client_that_closes_stdout_ends_the_session() {
    let dir = project();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    std::io::Write::write_all(
        child.stdin.as_mut().unwrap(),
        format!("{request}\n").as_bytes(),
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

/// Linux: `/dev/full` refuses every write with "no space left on device".
/// Elsewhere a file opened only to read refuses every write.
#[test]
fn another_stdout_error_gives_exit_code_2() {
    let dir = project();
    #[cfg(target_os = "linux")]
    let refused = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    #[cfg(not(target_os = "linux"))]
    let refused = {
        let path = dir.path().join("read-only");
        std::fs::write(&path, "").unwrap();
        std::fs::File::open(path).unwrap()
    };
    let output = reproit(dir.path(), &["bugs"], refused.into());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(
        stderr.matches("error: cannot write to stdout").count(),
        1,
        "{stderr}"
    );
}
