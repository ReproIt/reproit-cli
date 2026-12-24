//! The error messages of the CLI say what to do next.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

use reproit_cli::key::key_hex;
use reproit_cli::project::Project;
use reproit_cli::urls::DepUrl;

mod common;
use common::{edit_config, failed_capture, fake_cloud, reproit, text};

const ID: &str = "f-1797166490000-00000001";

fn init(dir: &Path, extra: &[&str]) {
    let args = [&["init"][..], extra].concat();
    let out = reproit(dir, &[], &args);
    assert!(out.status.success(), "{out:?}");
}

fn other_key(dir: &Path) {
    std::fs::write(dir.join(".reproit/local.key"), "ab".repeat(32)).unwrap();
}

#[test]
fn key_errors_say_what_not_to_do_and_what_to_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = key_hex(None, tmp.path()).unwrap_err().to_string();
    let hint = r#"Do not run "reproit init": a new key cannot open existing captures."#;
    assert!(missing.contains(hint), "{missing}");
    let bad = key_hex(Some("zz".into()), tmp.path()).unwrap_err().to_string();
    assert!(bad.ends_with("Copy the whole line from .reproit/local.key."), "{bad}");
}

/// Windows editors and PowerShell 5.1 add a byte order mark that no editor shows.
#[test]
fn a_key_file_with_a_byte_order_mark_opens_or_names_the_encoding() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".reproit")).unwrap();
    let file = tmp.path().join(".reproit/local.key");
    let key = "ab".repeat(32);
    std::fs::write(&file, format!("\u{feff}{key}\r\n")).unwrap();
    assert_eq!(key_hex(None, tmp.path()).unwrap(), key);
    let units = || format!("\u{feff}{key}\r\n").encode_utf16().collect::<Vec<_>>();
    let little: Vec<u8> = units().into_iter().flat_map(u16::to_le_bytes).collect();
    let big: Vec<u8> = units().into_iter().flat_map(u16::to_be_bytes).collect();
    for bytes in [little, big] {
        std::fs::write(&file, bytes).unwrap();
        let err = key_hex(None, tmp.path()).unwrap_err().to_string();
        assert!(err.contains("local.key is saved as UTF-16. Save it as UTF-8."), "{err}");
    }
}

#[test]
fn a_missing_api_key_names_the_configured_variable_and_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--cloud"]);
    edit_config(dir, r#""REPROIT_API_KEY""#, r#""TEAM_KEY""#);
    let shown = text(&reproit(dir, &[("TEAM_KEY", "")], &["list"]));
    let want = "TEAM_KEY is not set. Create a key at https://cloud.reproit.com/app/settings \
                (ci for CI, ingest for production), then export it.";
    assert!(shown.contains(want), "{shown}");
}

#[test]
fn a_revoked_api_key_names_the_configured_variable_and_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--cloud"]);
    edit_config(dir, r#""REPROIT_API_KEY""#, r#""TEAM_KEY""#);
    let url = fake_cloud(401, r#"{"error":"invalid or missing API key"}"#);
    edit_config(dir, "https://cloud.reproit.com", &url);
    let shown = text(&reproit(dir, &[("TEAM_KEY", "reproit_live_x")], &["list"]));
    let want =
        format!("TEAM_KEY is invalid or revoked (401). Create a new key at {url}/app/settings.");
    assert!(shown.contains(&want) && !shown.contains("reproit_live_x"), "{shown}");
}

#[test]
fn a_capture_of_another_key_is_named() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--", "true"]);
    let capture = failed_capture(1_797_166_490_000, None);
    Project::at(dir.to_path_buf()).unwrap().write_check(&capture).unwrap();
    other_key(dir);
    for args in [&["check"][..], &["list", "--kept"]] {
        let shown = text(&reproit(dir, &[], args));
        let want = format!(
            "this REPROIT_KEY did not seal .reproit/checks/{}.cap. Export the key from the \
             machine or secret store that recorded it.",
            capture.id
        );
        assert!(shown.contains(&want), "{args:?}: {shown}");
    }
}

#[tokio::test]
async fn a_trace_with_captures_that_do_not_open_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--", "true"]);
    let capture = failed_capture(1_797_166_490_000, Some("t-locked"));
    Project::at(dir.to_path_buf()).unwrap().store.save(&capture).await.unwrap();
    other_key(dir);
    let shown = text(&reproit(dir, &[], &["trace", "t-locked", "--service", "api=."]));
    let want = format!(
        "1 captures could not be opened: cannot load capture {id}: this REPROIT_KEY did not \
         seal {id}.",
        id = capture.id
    );
    assert!(shown.contains(&want), "{shown}");
}

#[test]
fn a_busy_proxy_port_names_the_config_key() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--", "true"]);
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = held.local_addr().unwrap().to_string();
    let config = std::fs::read_to_string(dir.join(".reproit/config.toml")).unwrap();
    let line = config.lines().find(|l| l.starts_with("redis = \"127.")).unwrap();
    edit_config(dir, line, &format!("redis = \"{addr}\""));
    let out = reproit(dir, &[("REDIS_URL", "redis://127.0.0.1:1")], &["proxy", "--", "true"]);
    let want = format!(
        "{addr} is in use. Stop the other \"reproit proxy\", or change [proxy] redis in \
         .reproit/config.toml."
    );
    assert!(text(&out).contains(&want), "{}", text(&out));
}

#[test]
fn a_missing_system_file_gives_the_command() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--", "true"]);
    let want = "no .reproit/system.toml. Create it (see [[service]] in docs/traces.md), or run: \
                reproit trace t-abc --service api=.";
    for args in [&["trace", "t-abc"][..], &["keep", "t-abc"]] {
        let shown = text(&reproit(dir, &[], args));
        assert!(shown.contains(want), "{args:?}: {shown}");
    }
}

#[test]
fn a_bad_port_suggests_percent_encoding_and_hides_the_password() {
    for url in ["postgres://u:pa/ss@db/x", "redis://u:pa#ss@db", "mysql://u:pa?ss@db/x"] {
        let err = format!("{:#}", DepUrl::parse(url).unwrap_err());
        assert_eq!(err, "bad port. If the password has / # or ?, percent-encode it.", "{url}");
    }
}

#[test]
fn a_bad_call_key_lists_every_protocol() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &["--", "true"]);
    let shown = text(&reproit(dir, &[], &[ID, "--answer", "nope", "{}"]));
    assert!(shown.contains("|mysql|mssql|"), "{shown}");
}

#[test]
fn a_proxy_with_no_command_says_that_it_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init(dir, &[]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("proxy")
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let want = "reproit: proxies are ready. Start the app with these variables, or run: \
                reproit proxy -- <command>";
    let (tx, lines) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        BufReader::new(stderr).lines().map_while(Result::ok).for_each(|l| {
            let _ = tx.send(l);
        });
    });
    let limit = std::time::Duration::from_secs(20);
    let found = std::iter::from_fn(|| lines.recv_timeout(limit).ok()).any(|line| line == want);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(found, "no ready line");
}
