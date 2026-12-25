//! The app as a process of a replay: its timezone, the workers of a launcher, and the script
//! that Windows runs for a name such as `npm`. The app is this test binary again.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use reproit_cli::project::Project;
use reproit_cli::{hash_seed, timezone};
use reproit_record::{Body, Call, Capture, Effect, PgStep, Reply};
use serde_json::{Value, json};

mod common;
use common::{app_port, failed_capture, reproit};

/// What the test binary does when `reproit` starts it. Unset, `app` and `launcher` do nothing.
const APP_ENV: &str = "REPROIT_TEST_APP";
/// Ends a worker that nothing stopped, so that a failing test leaves no process.
const WORKER_LIFE: Duration = Duration::from_secs(45);
/// Far below `WORKER_LIFE`, and far above the time that a replay needs.
const PROMPT: Duration = Duration::from_secs(30);

/// Answers 500 to the recorded request, but only in the timezone that `APP_ENV` names.
#[test]
fn app() {
    let Ok(want) = std::env::var(APP_ENV) else { return };
    std::thread::spawn(|| {
        std::thread::sleep(WORKER_LIFE);
        std::process::exit(1);
    });
    let status = if std::env::var("TZ").unwrap_or_default() == want { 500 } else { 200 };
    common::serve(16, |_| (status, Some(json!({"status": status, "error": null})), String::new()));
}

/// Fails each request with its `PYTHONHASHSEED` as the error. `APP_ENV` is the number of
/// connections: replay also connects to see that the app listens.
#[test]
fn seed_app() {
    let Ok(connections) = std::env::var(APP_ENV) else { return };
    let seed = std::env::var("PYTHONHASHSEED").unwrap_or_default();
    let error = json!({"kind": "Error", "message": format!("seed<{seed}>")});
    let connections = connections.parse().unwrap();
    common::serve(connections, |_| {
        (500, Some(json!({"status": 500, "error": error})), String::new())
    });
}

/// Starts `app` as its own child and waits for it, as `uv run uvicorn` does.
#[test]
fn launcher() {
    if std::env::var(APP_ENV).is_err() {
        return;
    }
    let port = app_port().to_string();
    let args = ["--exact", "app", "--nocapture", "--", "--port", &port];
    Command::new(std::env::current_exe().unwrap()).args(args).status().unwrap();
}

/// A project whose command is `program` running the test `entry`, with `capture` in the sink.
async fn project(dir: &Path, program: &str, entry: &str, capture: &Capture) {
    let args = ["init", "--", program, "--exact", entry, "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &args);
    assert!(init.status.success(), "{init:?}");
    Project::at(dir.to_path_buf()).unwrap().store.save(capture).await.unwrap();
}

fn exe() -> String {
    std::env::current_exe().unwrap().display().to_string()
}

fn result(dir: &Path, env: &[(&str, &str)], id: &str) -> Value {
    let out = reproit(dir, env, &[id, "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    json!([json["result"], json["upstream_sockets"]])
}

#[tokio::test]
async fn replay_runs_the_app_in_the_recorded_timezone() {
    let tmp = tempfile::tempdir().unwrap();
    let mut capture = failed_capture(1_797_166_490_000, None);
    capture.timezone = Some("UTC".to_owned());
    project(tmp.path(), &exe(), "app", &capture).await;
    let env = [(APP_ENV, "UTC"), ("TZ", "America/Los_Angeles")];
    assert_eq!(result(tmp.path(), &env, capture.id.as_str()), json!(["still_fails", 0]));
}

/// Python orders a `set` of strings by this seed, and with it the SQL that lists one. The recorded
/// seed wins over the shell, and an older capture leaves the shell alone.
#[tokio::test]
async fn replay_gives_the_app_the_recorded_hash_seed() {
    for (recorded, want) in [(Some(4_294_967_295), "seed<4294967295>"), (None, "seed<7>")] {
        let tmp = tempfile::tempdir().unwrap();
        let mut capture = failed_capture(1_797_166_490_000, None);
        capture.python_hash_seed = recorded;
        project(tmp.path(), &exe(), "seed_app", &capture).await;
        let env = [(APP_ENV, "16"), ("PYTHONHASHSEED", "7")];
        let out = reproit(tmp.path(), &env, &[capture.id.as_str(), "--json"]);
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["error"]["message"], want, "{json}");
    }
}

/// Sends `GET /x` once the app listens, and waits for the answer.
fn send_request(port: u16) {
    let start = Instant::now();
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(err) => assert!(start.elapsed() < PROMPT, "the app does not listen: {err}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    stream.write_all(b"GET /x HTTP/1.1\r\nx-reproit-op: op\r\n\r\n").unwrap();
    stream.read_to_end(&mut Vec::new()).unwrap();
}

/// `reproit proxy` keeps a seed of the shell, and else draws one, so that every capture has it.
#[tokio::test]
async fn record_gives_the_app_a_hash_seed_and_keeps_it() {
    for shell in ["41", "random"] {
        let tmp = tempfile::tempdir().unwrap();
        let init = reproit(tmp.path(), &[], &["init", "--", "app"]);
        assert!(init.status.success(), "{init:?}");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let client = std::thread::spawn(move || send_request(port));
        let env = [(APP_ENV, "1"), ("PYTHONHASHSEED", shell)];
        let port = port.to_string();
        let app = [&exe(), "--exact", "seed_app", "--nocapture", "--", "--port", &port];
        let out = reproit(tmp.path(), &env, &[&["proxy", "--"][..], &app].concat());
        client.join().unwrap();
        let store = Project::at(tmp.path().to_path_buf()).unwrap().store;
        let ids = store.list().await.unwrap();
        let [id] = ids.as_slice() else { panic!("{} captures: {out:?}", ids.len()) };
        let capture = store.load(id).await.unwrap();
        let seed = capture.python_hash_seed.unwrap();
        assert_eq!(capture.outcome.error.as_ref().unwrap().message, format!("seed<{seed}>"));
        assert_eq!(seed == 41, shell == "41");
    }
    assert_eq!(hash_seed::for_record(Some("junk")), None, "Python refuses it by itself");
    assert_ne!(hash_seed::for_record(None), hash_seed::for_record(None));
}

/// A capture of an older version names no timezone, so `TZ` in the shell still reaches the app.
#[tokio::test]
async fn an_old_capture_replays_in_the_timezone_of_the_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project(tmp.path(), &exe(), "app", &capture).await;
    let env = [(APP_ENV, "Asia/Tokyo"), ("TZ", "Asia/Tokyo")];
    assert_eq!(result(tmp.path(), &env, capture.id.as_str()), json!(["still_fails", 0]));
}

/// A caller that reads the stderr of `reproit` to its end must not wait for a worker that the
/// launcher left. `Command::output` reads it to its end.
#[tokio::test]
async fn replay_ends_the_workers_of_a_launcher() {
    let tmp = tempfile::tempdir().unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project(tmp.path(), &exe(), "launcher", &capture).await;
    let start = Instant::now();
    let env = [(APP_ENV, "UTC"), ("TZ", "UTC")];
    assert_eq!(result(tmp.path(), &env, capture.id.as_str()), json!(["still_fails", 0]));
    let took = start.elapsed();
    assert!(took < PROMPT, "a worker held stderr open for {took:?}");
}

/// `command = ["npm", "start"]` from a Linux config: on Windows `npm` is `npm.cmd`.
#[cfg(windows)]
#[tokio::test]
async fn windows_finds_the_cmd_file_of_a_command() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin with space");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("fakenpm.cmd"), format!("@\"{}\" %*\r\n", exe())).unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project(tmp.path(), "fakenpm", "app", &capture).await;
    let path = format!("{};{}", bin.display(), std::env::var("PATH").unwrap());
    let env = [(APP_ENV, "UTC"), ("TZ", "UTC"), ("PATH", path.as_str())];
    assert_eq!(result(tmp.path(), &env, capture.id.as_str()), json!(["still_fails", 0]));
}

#[test]
fn the_host_timezone_comes_from_tz_then_the_os_then_localtime() {
    let os = || Some("Europe/Berlin".to_owned());
    let none = || None;
    let name = |env, os| timezone::resolve(env, os, none);
    for (env, want) in [
        ("America/Los_Angeles", "America/Los_Angeles"),
        (":UTC", "UTC"),
        ("", "UTC"),
        ("UTC+8", "UTC+8"),
        (":/usr/share/zoneinfo/Asia/Tokyo", "Asia/Tokyo"),
        // Some images set this to save a file check on each call. It names no timezone.
        (":/etc/localtime", "Europe/Berlin"),
    ] {
        assert_eq!(name(Some(env), os()).as_deref(), Some(want), "{env}");
    }
    assert_eq!(name(None, os()), os());
    // A copied `/etc/localtime` has no name. Its last line is the POSIX rule.
    let copy = || Some(b"TZif2\0\0\nPST8PDT,M3.2.0,M11.1.0\n".to_vec());
    let rule = timezone::resolve(None, None, copy);
    assert_eq!(rule.as_deref(), Some("PST8PDT,M3.2.0,M11.1.0"));
    assert_eq!(timezone::resolve(None, None, || Some(b"junk".to_vec())), None);
    assert_eq!(name(None, None).is_some(), cfg!(unix));
}

fn insert(at: &str) -> Call {
    let sql = "INSERT INTO audits (at) VALUES ($1)".to_owned();
    Call::Postgres {
        steps: vec![PgStep {
            sql,
            params: vec![Some(Body::Text(at.to_owned()))],
            execute: true,
            ..PgStep::default()
        }],
    }
}

/// The app sends the recorded instant with the offset of this machine. The message must name the
/// timezone, because the code did not change.
#[test]
fn a_divergence_by_utc_offset_alone_names_the_timezone() {
    let mut capture = failed_capture(1_797_166_490_000, None);
    let effect = |at| Effect::new(insert(at), Reply::Postgres { wire: Body::default() });
    let hint = |want, got, capture: &Capture| {
        let (want, got) = (effect(want), effect(got));
        let diverged = json!({"expected": {"key": want.key, "call": want.call},
            "actual": {"key": got.key, "call": got.call}});
        timezone::with_hint(diverged, capture)["hint"].as_str().map(str::to_owned)
    };
    let (utc, pst) = ("2026-12-24T10:01:30.631+00:00", "2026-12-24T02:01:30.631-08:00");
    let text = hint(utc, pst, &capture).unwrap();
    let run = if cfg!(windows) { "$env:TZ='UTC'; reproit f-" } else { "TZ=UTC reproit f-" };
    assert!(text.contains(run), "{text}");
    let text = hint(pst, utc, &capture).unwrap();
    assert!(text.contains("recorded with -08:00") && !text.contains("TZ=UTC"), "{text}");
    // Another instant is a real change, and so is any other text.
    assert_eq!(hint(utc, "2026-12-24T02:01:31.631-08:00", &capture), None);
    assert_eq!(hint(utc, "now", &capture), None);
    capture.timezone = Some("UTC".to_owned());
    assert_eq!(hint(utc, pst, &capture), None);
}

/// An image with no CA certificates still records with a local sink, which makes no HTTPS call.
#[cfg(target_os = "linux")]
#[test]
fn proxy_starts_without_system_ca_certificates() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    assert!(reproit(tmp.path(), &[], &["init", "--", "true"]).status.success());
    let config = tmp.path().join(".reproit/config.toml");
    let toml = std::fs::read_to_string(&config).unwrap();
    let ports = toml.lines().map(|l| match l.split_once("127.0.0.1:") {
        Some((head, _)) if !l.starts_with('#') => format!("{head}127.0.0.1:0\""),
        _ => l.to_owned(),
    });
    std::fs::write(&config, ports.collect::<Vec<_>>().join("\n")).unwrap();
    let empty = empty.display().to_string();
    let env = [("SSL_CERT_FILE", empty.as_str()), ("SSL_CERT_DIR", "")];
    let out = reproit(tmp.path(), &env, &["proxy", "--", "true"]);
    assert!(out.status.success(), "{}", common::text(&out));
}
