//! `reproit check --from-cloud`: the success baseline from a mock Repro It Cloud, downloaded,
//! opened with the local key, and replayed against this test binary as the app.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reproit_cli::project::Project;
use reproit_record::{Body, HttpResponse, Kind};
use serde_json::{Value, json};

mod common;
use common::{read_head, text};

/// The body that `baseline_app` answers. Unset, `baseline_app` does nothing.
const BODY_ENV: &str = "REPROIT_TEST_BASELINE_BODY";
const RECORDED: &str = r#"{"total_cents": 2900}"#;
const KEY: &str = "reproit_live_test";

/// A mock Cloud: the baseline IDs in order, the sealed blobs, and every request it saw.
#[derive(Default)]
struct Cloud {
    ids: Vec<String>,
    blobs: HashMap<String, Vec<u8>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl Cloud {
    fn serve(self) -> (String, Arc<Self>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let cloud = Arc::new(self);
        let (shared, url) = (cloud.clone(), base.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (cloud, url) = (shared.clone(), url.clone());
                std::thread::spawn(move || cloud.answer(&mut stream.unwrap(), &url));
            }
        });
        (base, cloud)
    }

    fn answer(&self, stream: &mut TcpStream, base: &str) {
        let head = read_head(stream);
        let line = head.lines().next().unwrap_or_default().to_owned();
        let len = head.lines().find_map(|l| l.strip_prefix("content-length: "));
        let mut body = vec![0; len.map_or(0, |n| n.trim().parse().unwrap())];
        stream.read_exact(&mut body).unwrap();
        self.seen.lock().unwrap().push((line.clone(), String::from_utf8(body).unwrap()));
        let path = line.split(' ').nth(1).unwrap_or_default();
        let reply = if path.starts_with("/v1/captures/baseline?") {
            serde_json::to_vec(&self.ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>())
        } else if let Some(id) = path.strip_suffix("/download-url") {
            let id = id.trim_start_matches("/v1/captures/");
            serde_json::to_vec(&json!({"url": format!("{base}/blob/{id}"), "method": "GET"}))
        } else if let Some(id) = path.strip_prefix("/blob/") {
            Ok(self.blobs[id].clone())
        } else {
            serde_json::to_vec(&json!({"stored": 1}))
        };
        let reply = reply.unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            reply.len()
        );
        let _ = stream.write_all(&[head.as_bytes(), &reply].concat());
    }

    /// The requests whose line starts with `prefix`. `read_head` gives the line in lowercase.
    fn seen(&self, prefix: &str) -> Vec<(String, String)> {
        let (seen, prefix) = (self.seen.lock().unwrap(), prefix.to_lowercase());
        seen.iter().filter(|(line, _)| line.starts_with(&prefix)).cloned().collect()
    }
}

/// A git project whose app is `baseline_app`, and a mock Cloud that holds `count` success
/// captures, sealed with the project key, as its baseline in an order that is not ID order.
fn project(dir: &Path, count: u64) -> (Arc<Cloud>, Vec<String>) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "baseline_app", "--nocapture", "--", "--port", "1"];
    assert!(common::reproit(dir, &[], &args).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let mut cloud = Cloud::default();
    for n in 0..count {
        let mut capture = common::failed_capture(1_797_166_490_000 + n, None);
        (capture.kind, capture.outcome.status) = (Kind::Success, 200);
        let body = Body::Text(RECORDED.to_owned());
        capture.outcome.response = Some(HttpResponse { status: 200, headers: vec![], body });
        let path = dir.join("sealed.cap");
        project.write_sealed(&path, &capture).unwrap();
        cloud.blobs.insert(capture.id.to_string(), std::fs::read(&path).unwrap());
        cloud.ids.push(capture.id.to_string());
    }
    cloud.ids.reverse();
    cloud.ids.rotate_left(usize::from(count > 0));
    let ids = cloud.ids.clone();
    let (base, cloud) = cloud.serve();
    assert!(common::reproit(dir, &[], &["init", "--cloud", &base]).status.success());
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "pr-1"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t.test",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    (cloud, ids)
}

fn check(dir: &Path, body: &str, args: &[&str]) -> Output {
    let env = [(BODY_ENV, body), ("REPROIT_API_KEY", KEY)];
    common::reproit(dir, &env, &[&["check", "--from-cloud"][..], args].concat())
}

fn json_ids(out: &Output) -> Vec<String> {
    let json: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(out)));
    let checks = json["checks"].as_array().unwrap();
    checks.iter().map(|c| c["id"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn from_cloud_replays_the_baseline_in_order_and_reports_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (cloud, ids) = project(dir, 4);
    let service = dir.file_name().unwrap().to_string_lossy().into_owned();
    let pass = check(dir, RECORDED, &["--limit", "4", "--jobs", "4", "--json", "--diff"]);
    assert_eq!(pass.status.code(), Some(0), "{}", text(&pass));
    assert_eq!(json_ids(&pass), ids, "the output keeps the baseline order");
    let want = format!("GET /v1/captures/baseline?limit=4&service={service} HTTP/1.1");
    assert_eq!(cloud.seen("GET /v1/captures/baseline")[0].0, want.to_lowercase());
    assert_eq!(cloud.seen("GET /blob/").len(), 4, "each blob downloads once");
    let report: Value = serde_json::from_str(&cloud.seen("POST /v1/checks/report")[0].1).unwrap();
    assert_eq!((&report["branch"], &report["baseline"]), (&json!("pr-1"), &json!(true)));
    assert_eq!(report["results"].as_array().unwrap().len(), 4);

    // From the cache now, with every completion order the jitter of the app gives.
    let regressed = check(dir, r#"{"total_cents": 290}"#, &["--jobs", "4", "--json"]);
    assert_eq!(regressed.status.code(), Some(1), "{}", text(&regressed));
    assert_eq!(json_ids(&regressed), ids);
    assert_eq!(cloud.seen("GET /blob/").len(), 4);
    let plain = check(dir, r#"{"total_cents": 290}"#, &["--jobs", "4"]);
    let lines: Vec<String> =
        text(&plain).lines().filter(|l| l.starts_with("REGRESSION")).map(str::to_owned).collect();
    let want: Vec<String> =
        ids.iter().map(|id| format!("REGRESSION [success] {id}: status 200")).collect();
    assert_eq!(lines, want, "{}", text(&plain));
    assert!(text(&plain).contains("$.total_cents: recorded 2900, replayed 290"));

    let answer = dir.join("answer.json");
    std::fs::write(&answer, r#"{"status": 200, "body": {"ok": true}}"#).unwrap();
    let answer = answer.display().to_string();
    let flip = [
        "--value",
        "opt_enabled=false",
        "--markdown",
        "--answer",
        "http:get:3fa2c4e1b0d9",
        &answer,
    ];
    let what_if = check(dir, RECORDED, &flip);
    assert_eq!(what_if.status.code(), Some(1), "{}", text(&what_if));
    let shown = text(&what_if);
    assert!(shown.contains("Verified 0 bug checks, 4 success flows."), "{shown}");
    assert!(shown.contains("not reported to Repro It Cloud: --value"), "{shown}");
    assert_eq!(cloud.seen("POST /v1/checks/report").len(), 3, "the what-if run sent nothing");
}

#[test]
fn from_cloud_fails_clearly_without_cloud_or_a_baseline() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init"]).status.success());
    let local = check(dir, RECORDED, &[]);
    assert_eq!(local.status.code(), Some(2));
    assert!(
        text(&local).contains("run `reproit init --cloud` and set $REPROIT_API_KEY"),
        "{}",
        text(&local)
    );
    let (_cloud, _) = project(dir, 0);
    let empty = check(dir, RECORDED, &[]);
    assert_eq!(empty.status.code(), Some(2));
    assert!(
        text(&empty).contains("Repro It Cloud has no success captures for service"),
        "{}",
        text(&empty)
    );
    let no_key = common::reproit(dir, &[], &["check", "--from-cloud"]);
    assert!(text(&no_key).contains("REPROIT_API_KEY is not set."), "{}", text(&no_key));
}

/// With no kept check there is nothing to report, but a key that Cloud refuses must still fail CI.
#[test]
fn a_check_with_no_kept_checks_still_proves_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (cloud, _) = project(dir, 0);
    let run = |args: &[&str]| common::reproit(dir, &[("REPROIT_API_KEY", KEY)], args);
    let good = run(&["check"]);
    assert_eq!(good.status.code(), Some(0), "{}", text(&good));
    assert!(text(&good).contains("it accepts the API key"), "{}", text(&good));
    assert_eq!(cloud.seen("").len(), 1, "one read, and no empty report");
    let refused = common::fake_cloud(401, "");
    assert!(common::reproit(dir, &[], &["init", "--cloud", &refused]).status.success());
    let bad = run(&["check"]);
    assert_eq!(bad.status.code(), Some(2), "{}", text(&bad));
    let want = "\nthe API key was refused (401): REPROIT_API_KEY is invalid or revoked";
    assert!(text(&bad).contains(want), "{}", text(&bad));
    let bad: Value = serde_json::from_slice(&run(&["check", "--json"]).stdout).unwrap();
    assert_eq!(bad["reported"], json!(false), "{bad}");
}

/// The app under replay. It answers `BODY_ENV`, or a zero total when replay sets the
/// `opt_enabled` value to false, after a random delay so that replays finish out of order.
#[test]
fn baseline_app() {
    let Ok(body) = std::env::var(BODY_ENV) else { return };
    common::serve(16, |ticks| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        std::thread::sleep(Duration::from_millis(u64::from(nanos.subsec_nanos() % 300)));
        let on = ticks["ticks"]["values"]["opt_enabled"][0].as_bool().unwrap_or(true);
        let body = if on { body.clone() } else { r#"{"total_cents": 0}"#.to_owned() };
        let response = json!({"status": 200, "headers": [], "body": {"text": body}});
        (200, Some(json!({"status": 200, "error": null, "response": response})), body)
    });
}
