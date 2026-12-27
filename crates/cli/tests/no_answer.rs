//! A replayed request that gets no whole answer. Its verdict must never be `fixed`, also when the
//! SDK says that the request ended well: older SDKs send that `end` when the connection closes.

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;

use reproit_cli::project::Project;
use reproit_record::{Capture, CaptureStatus, Kind};
use serde_json::{Value, json};

mod common;
use common::{Shim, app_port, edit_config, failed_capture, read_head, reproit, text};

/// How `app` treats the request. Unset, `app` does nothing.
const MODE_ENV: &str = "REPROIT_TEST_NO_ANSWER";
/// Set: `app` also reports this error in its `end`.
const ERROR_ENV: &str = "REPROIT_TEST_NO_ANSWER_ERROR";

/// Sends `end` with status 200 and then no whole answer, as `MODE_ENV` says.
#[test]
fn app() {
    let Ok(mode) = std::env::var(MODE_ENV) else { return };
    let mut shim = Shim::connect(&std::env::var("REPROIT_CONTROL").unwrap());
    let listener = TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        if read_head(&mut stream).is_empty() {
            continue;
        }
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        shim.frame(&json!({"id": 2, "t": "start", "op": "op", "req": req}));
        let error = std::env::var(ERROR_ENV).ok();
        let error = error.map(|message| json!({"kind": "Error", "message": message}));
        let outcome = json!({"status": 200, "error": error});
        shim.frame(&json!({"id": 3, "t": "end", "op": "op", "outcome": outcome, "ticks": {}}));
        let head = "HTTP/1.1 200 OK\r\n";
        let _ = match mode.as_str() {
            "hang" => {
                std::thread::sleep(std::time::Duration::from_secs(20));
                Ok(())
            }
            "drop" => Ok(()),
            "short" => write!(stream, "{head}content-length: 9\r\n\r\nhalf"),
            "short-chunks" => {
                write!(stream, "{head}transfer-encoding: chunked\r\n\r\n4\r\nhalf\r\n")
            }
            "whole" => {
                write!(stream, "{head}transfer-encoding: chunked\r\n\r\n4\r\nhalf\r\n0\r\n\r\n")
            }
            "until-close" => write!(stream, "{head}\r\nhalf"),
            other => panic!("{other}"),
        };
    }
}

async fn project(dir: &Path, capture: &Capture) -> Project {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &args);
    assert!(init.status.success(), "{init:?}");
    edit_config(dir, "request_timeout_ms = 30000", "request_timeout_ms = 700");
    let project = Project::at(dir.to_path_buf()).unwrap();
    project.store.save(capture).await.unwrap();
    project
}

/// The exit code, result, and message of one replay.
fn replay(dir: &Path, id: &str, env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let out = reproit(dir, env, &[id, "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    let field = |name: &str| json[name].as_str().unwrap_or_default().to_owned();
    (out.status.code(), field("result"), field("message"))
}

#[tokio::test]
async fn a_request_without_a_whole_answer_is_never_fixed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut capture = failed_capture(1_797_166_490_000, None);
    let project = project(dir, &capture).await;
    for kind in [Kind::Failure, Kind::Success] {
        capture.kind = kind;
        capture.outcome.status = if kind == Kind::Success { 200 } else { 500 };
        project.store.save(&capture).await.unwrap();
        for (mode, why) in [
            ("hang", "did not answer within 700 ms"),
            ("drop", "no HTTP status line"),
            ("short", "before the end of the response"),
            ("short-chunks", "before the end of the response"),
        ] {
            let (code, result, message) = replay(dir, capture.id.as_str(), &[(MODE_ENV, mode)]);
            assert_eq!((code, result.as_str()), (Some(2), "error"), "{kind:?} {mode}: {message}");
            assert!(message.contains(why), "{mode}: {message}");
        }
        for mode in ["whole", "until-close"] {
            let (code, result, _) = replay(dir, capture.id.as_str(), &[(MODE_ENV, mode)]);
            assert_eq!(code, Some(0), "{kind:?} {mode}: {result}");
        }
    }
}

#[tokio::test]
async fn keep_and_check_refuse_a_request_that_hangs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let capture = failed_capture(1_797_166_490_000, None);
    let project = project(dir, &capture).await;
    let env = [(MODE_ENV, "hang")];
    let keep = reproit(dir, &env, &["keep", capture.id.as_str()]);
    assert_eq!(keep.status.code(), Some(2), "{}", text(&keep));
    assert!(!project.check_path(&capture.id).exists(), "kept: {}", text(&keep));
    project.write_check(&capture).unwrap();
    let check = reproit(dir, &env, &["check"]);
    assert_eq!(check.status.code(), Some(2), "{}", text(&check));
    assert!(!text(&check).contains("PASS"), "{}", text(&check));
}

/// No answer is the recorded failure of a crash. An error that the SDK reports for a dropped
/// response is a failure too, so both keep their verdict.
#[tokio::test]
async fn a_recorded_crash_or_a_reported_error_still_fails_without_an_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut capture = failed_capture(1_797_166_490_000, None);
    let project = project(dir, &capture).await;
    for mode in ["hang", "drop", "short"] {
        let env = [(MODE_ENV, mode), (ERROR_ENV, "boom")];
        let (code, result, message) = replay(dir, capture.id.as_str(), &env);
        assert_eq!((code, result.as_str()), (Some(1), "still_fails"), "{mode}: {message}");
    }
    capture.status = CaptureStatus::ProcessCrashed;
    project.store.save(&capture).await.unwrap();
    for mode in ["hang", "drop", "short"] {
        let (code, result, message) = replay(dir, capture.id.as_str(), &[(MODE_ENV, mode)]);
        assert_eq!((code, result.as_str()), (Some(1), "still_fails"), "{mode}: {message}");
    }
}
