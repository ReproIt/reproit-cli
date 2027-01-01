//! `check --warm`, `--shard`, and `--route` with the real binary. The app is this test binary
//! again. It keeps state between two requests, which is what a shared process must not hide.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

use reproit_cli::project::Project;
use reproit_record::{Body, Call, Capture, CaptureId, Effect, Kind, Reply};
use serde_json::{Value, json};

mod common;
use common::{Shim, app_port, read_head, reproit, text};

/// What the app does wrong, or `healthy`. Unset, `fake_app` does nothing.
const APP_ENV: &str = "REPROIT_TEST_WARM_APP";

/// A success check of `GET /item/<n>` that calls `paths` of `api.test`.
fn capture(n: u32, paths: &[&str]) -> Capture {
    let ms = 1_797_166_490_000 + u64::from(n);
    let mut capture = common::failed_capture(ms, None);
    capture.id = CaptureId::new(ms, n);
    capture.op_id = format!("op{n}").try_into().unwrap();
    capture.kind = Kind::Success;
    capture.request.target = format!("/item/{n}");
    capture.outcome.status = 200;
    for path in paths {
        let call = Call::Http {
            method: "GET".into(),
            url: format!("http://api.test{path}"),
            headers: vec![],
            body: Body::default(),
        };
        let (headers, body, trailers) = (vec![], Body::default(), vec![]);
        capture
            .effects
            .push(Effect::new(call, Reply::Http { status: 200, headers, body, trailers }));
    }
    capture
}

fn project(dir: &Path, captures: &[Capture]) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let argv = ["init", "--", &exe, "--exact", "fake_app", "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &argv);
    assert!(init.status.success(), "{init:?}");
    let project = Project::at(dir.to_path_buf()).unwrap();
    std::fs::create_dir_all(project.checks_dir()).unwrap();
    for capture in captures {
        project.write_sealed(&project.check_path(&capture.id), capture).unwrap();
    }
}

/// The exit code and the JSON of `reproit check <args>`.
fn check(dir: &Path, app: &str, args: &[&str]) -> (i32, Value) {
    let args = [&["check", "--json"], args].concat();
    let out = reproit(dir, &[(APP_ENV, app)], &args);
    let json = serde_json::from_slice(&out.stdout);
    (out.status.code().unwrap(), json.unwrap_or_else(|err| panic!("{err}: {}", text(&out))))
}

fn cold(json: &Value, why: &str) -> u64 {
    json["warm"]["cold"][why].as_u64().unwrap()
}

#[test]
fn healthy_checks_share_one_process() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = ["/a", "/b"];
    let captures: Vec<_> = (0..30).map(|n| capture(n, &paths[..n as usize % 3])).collect();
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "healthy", &["--warm"]);
    assert_eq!(code, 0, "{json}");
    assert_eq!((&json["warm"]["processes"], &json["warm"]["warm"]), (&json!(1), &json!(30)));
    let (code, json) = check(tmp.path(), "healthy", &["--warm", "--jobs", "4"]);
    assert_eq!((code, &json["warm"]["warm"]), (0, &json!(30)), "{json}");
}

/// The app reads `/a` once per process, and the defect is in what it does after that read. Warm
/// replay alone would pass each check but the first.
#[test]
fn a_defect_behind_a_cached_read_fails_as_in_a_new_process() {
    let tmp = tempfile::tempdir().unwrap();
    let captures: Vec<_> = (0..6).map(|n| capture(n, &["/a", "/b"])).collect();
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "cache", &["--warm"]);
    assert_eq!(code, 0, "{json}");
    assert_eq!((cold(&json, "skipped_call"), &json["warm"]["warm"]), (5, &json!(1)), "{json}");
    for args in [&["--warm"][..], &[]] {
        let (code, json) = check(tmp.path(), "cache,broken_read", args);
        assert_eq!(code, 1, "{json}");
        let failed =
            json["checks"].as_array().unwrap().iter().filter(|c| c["result"] == "regression");
        assert_eq!(failed.count(), 6, "{json}");
    }
}

/// From the third request on, the process answers 500. A new one is healthy.
#[test]
fn a_process_that_wears_out_gives_no_false_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let captures: Vec<_> = (0..8).map(|n| capture(n, &["/a"])).collect();
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "wears_out", &["--warm"]);
    assert_eq!(code, 0, "{json}");
    // Two pass, three do not and end the process, two pass in the next one, and one does not.
    assert_eq!((cold(&json, "not_passed"), &json["warm"]["warm"]), (4, &json!(4)), "{json}");
    assert_eq!(json["warm"]["passed_only_cold"], 4, "{json}");
}

#[test]
fn an_app_that_exits_after_each_request_gives_no_false_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let captures: Vec<_> = (0..4).map(|n| capture(n, &["/a"])).collect();
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "one_request", &["--warm"]);
    assert_eq!(code, 0, "{json}");
}

/// The defect is in the first request of each process, and every call is made. Only the first
/// capture of the process shows it, and the others must fail as they do in a new process.
#[test]
fn a_defect_of_the_first_request_fails_every_check() {
    let tmp = tempfile::tempdir().unwrap();
    let captures: Vec<_> = (0..8).map(|n| capture(n, &["/a"])).collect();
    project(tmp.path(), &captures);
    for args in [&["--warm"][..], &["--warm", "--jobs", "3"], &[]] {
        let (code, json) = check(tmp.path(), "first_request", args);
        assert_eq!(code, 1, "{json}");
        let failed = json["checks"].as_array().unwrap().iter().filter(|c| c["result"] != "pass");
        assert_eq!(failed.count(), 8, "{json}");
    }
}

/// The process ends after its second answer, as on an error that nobody handles. That answer was
/// right, and it still needs a new process, as the answer that a third request did not get.
#[test]
fn a_pass_before_the_process_ends_is_checked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let captures: Vec<_> = (0..3).map(|n| capture(n, &["/a"])).collect();
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "ends_after_two", &["--warm"]);
    assert_eq!(code, 0, "{json}");
    assert_eq!((cold(&json, "app_exited"), cold(&json, "not_passed")), (1, 1), "{json}");
}

/// A capture with another time zone, and one with another startup call, need their own process.
#[test]
fn captures_share_a_process_only_with_the_same_start() {
    let tmp = tempfile::tempdir().unwrap();
    let mut captures: Vec<_> =
        (0..6).map(|n| capture(n, &["/a", "/b"][..n as usize % 3])).collect();
    captures[1].timezone = Some("Asia/Tokyo".into());
    captures[2].boot = capture(9, &["/boot"]).effects;
    project(tmp.path(), &captures);
    let (code, json) = check(tmp.path(), "healthy", &["--warm"]);
    assert_eq!((code, &json["warm"]["processes"]), (0, &json!(3)), "{json}");
}

#[test]
fn shards_and_routes_select_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    project(dir, &(0..5).map(|n| capture(n, &["/a", "/b"][..n as usize % 3])).collect::<Vec<_>>());
    let total = |args: &[&str]| {
        let (code, json) = check(dir, "healthy", args);
        assert_eq!(code, 0, "{json}");
        json["checks"].as_array().unwrap().len()
    };
    assert_eq!((total(&["--shard", "1/2"]), total(&["--shard", "2/2", "--warm"])), (3, 2));
    assert_eq!(total(&["--shard", "7/7"]), 0);
    assert_eq!((total(&["--route", "GET /item/3"]), total(&["--route", "/item/*"])), (1, 5));
    let none = reproit(dir, &[(APP_ENV, "healthy")], &["check", "--route", "/nothing"]);
    assert_eq!(none.status.code(), Some(2), "{none:?}");
    assert!(text(&none).contains("no check matches"), "{none:?}");
}

/// Keeps each connection open, as real servers do.
#[test]
fn fake_app() {
    let Ok(defects) = std::env::var(APP_ENV) else { return };
    let has = |defect: &str| defects.split(',').any(|d| d == defect);
    let mut shim = Shim::connect(&std::env::var("REPROIT_CONTROL").unwrap());
    let proxy = std::env::var("HTTP_PROXY").unwrap().trim_start_matches("http://").to_owned();
    let listener = TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    let (mut served, mut cached) = (0, HashSet::new());
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        loop {
            let head = read_head(&mut stream);
            let Some(op) = head.lines().find_map(|l| l.strip_prefix("x-reproit-op: ")) else {
                break;
            };
            let n: usize = head.split(['/', ' ']).nth(3).unwrap().parse().unwrap();
            let target = format!("/item/{n}");
            let req =
                json!({"method": "GET", "target": target, "headers": [], "body": {"text": ""}});
            shim.frame(&json!({"id": 2, "t": "start", "op": op, "req": req}));
            served += 1;
            let paths: &[&str] = match n {
                _ if has("cache") => &["/a", "/b"],
                _ if !has("healthy") => &["/a"],
                _ => &["/a", "/b"][..n % 3],
            };
            let mut ok = !(has("wears_out") && served > 2 || has("first_request") && served == 1);
            for path in paths {
                if has("cache") && *path == "/a" && !cached.insert(*path) {
                    continue;
                }
                ok &= get(&proxy, path) == 200 && !(has("broken_read") && *path == "/a");
            }
            let status = if ok { 200 } else { 500 };
            let outcome = json!({"status": status, "error": null});
            shim.frame(&json!({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}}));
            let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\n\r\n");
            stream.write_all(reply.as_bytes()).unwrap();
            if has("one_request") || (has("ends_after_two") && served == 2) {
                return;
            }
            if head.contains("connection: close") {
                break;
            }
        }
    }
}

fn get(proxy: &str, path: &str) -> u16 {
    let mut stream = TcpStream::connect(proxy).unwrap();
    let host = "host: api.test\r\nconnection: close";
    write!(stream, "GET http://api.test{path} HTTP/1.1\r\n{host}\r\n\r\n").unwrap();
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    reply.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
}
