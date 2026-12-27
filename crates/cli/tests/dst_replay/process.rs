//! A few plans with the real `reproit` binary, its control server and proxies, and an app
//! process. A process per seed would be too slow, so this only shows that the parts that the
//! seeded test leaves out give the same verdicts.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

use reproit_cli::project::Project;
use reproit_cli::replay::Verdict;
use reproit_record::{CaptureId, OpId};
use serde_json::{Value, json};

use crate::answer::Fate;
use crate::app;
use crate::common::{Shim, app_port, edit_config, failed_capture, read_head, reproit, text};
use crate::dst::Rng;
use crate::plan::Plan;

/// The seed of the plan that `app` runs. Unset, `app` does nothing.
const SEED_ENV: &str = "REPROIT_TEST_DST_PLAN";
/// Set: `trace_app` runs.
const TRACE_ENV: &str = "REPROIT_TEST_DST_TRACE";

fn plan(seed: u64) -> Plan {
    Plan::new(&mut Rng::new(seed))
}

#[test]
fn app() {
    let Ok(seed) = std::env::var(SEED_ENV) else { return };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    app::run_process(&plan(seed.parse().unwrap()));
}

/// Two seeds for each way in which the answer can end.
fn seeds() -> Vec<u64> {
    let fits = |seed: &u64, fate: fn(&Fate) -> bool| {
        let plan = plan(*seed);
        plan.hop.is_none() && !plan.reads_queue && !plan.diff && fate(&plan.answer.fate)
    };
    let fates: [fn(&Fate) -> bool; 4] = [
        |fate| *fate == Fate::Whole,
        |fate| matches!(fate, Fate::Cut(_)),
        |fate| matches!(fate, Fate::Reset(_)),
        |fate| matches!(fate, Fate::Hang(_)),
    ];
    fates.iter().flat_map(|fate| (0..).filter(|seed| fits(seed, *fate)).take(2)).collect()
}

fn capture_id(seed: u64) -> CaptureId {
    CaptureId::new(1_797_166_490_000 + seed, 1)
}

fn check(dir: &Path, seed: u64) {
    let out =
        reproit(dir, &[(SEED_ENV, &seed.to_string())], &[capture_id(seed).as_str(), "--json"]);
    let plan = plan(seed);
    let shown = || format!("seed {seed}: {}\n{plan}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", shown()));
    let (result, code) =
        plan.expected().map_or(("error", 2), |v| (v.name(), Verdict::exit_code(v)));
    assert_eq!(json["result"], result, "{}", shown());
    assert_eq!(out.status.code(), Some(code), "{}", shown());
}

/// Makes a project in `dir` whose app is the test `app` of this file.
fn project(dir: &Path, app: &str) -> Project {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", app, "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &args);
    assert!(init.status.success(), "{init:?}");
    edit_config(dir, "request_timeout_ms = 30000", "request_timeout_ms = 700");
    Project::at(dir.to_path_buf()).unwrap()
}

/// Service `a` calls service `b` and answers 200 whatever comes back. Service `b` starts the
/// request and drops it.
#[test]
fn trace_app() {
    if std::env::var_os(TRACE_ENV).is_none() {
        return;
    }
    let hop = std::env::current_dir().unwrap().ends_with("b");
    let mut shim = Shim::connect(&std::env::var("REPROIT_CONTROL").unwrap());
    let listener = TcpListener::bind(("127.0.0.1", app_port())).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let head = read_head(&mut stream);
        let Some(op) = head.lines().find_map(|l| l.strip_prefix("x-reproit-op: ")) else {
            continue;
        };
        let req = json!({"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}});
        shim.frame(&json!({"id": 2, "t": "start", "op": op, "req": req}));
        if hop {
            continue;
        }
        let proxy = std::env::var("HTTP_PROXY").unwrap();
        let mut call = TcpStream::connect(proxy.trim_start_matches("http://")).unwrap();
        let get = "GET http://b.test/x HTTP/1.1\r\nhost: b.test\r\nconnection: close\r\n\r\n";
        call.write_all(get.as_bytes()).unwrap();
        let _ = call.read_to_end(&mut Vec::new());
        let outcome = json!({"status": 200, "error": null});
        shim.frame(&json!({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}}));
        stream.write_all(b"HTTP/1.1 200 X\r\ncontent-length: 0\r\n\r\n").unwrap();
    }
}

#[tokio::test]
async fn a_trace_with_a_hop_that_never_ends_is_not_fixed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for name in ["a", "b"] {
        std::fs::create_dir(dir.join(name)).unwrap();
        let project = project(&dir.join(name), "process::trace_app");
        let mut capture = failed_capture(1_797_166_490_000, Some("t1"));
        if name == "b" {
            capture.parent_op_id = Some(capture.op_id);
            capture.op_id = OpId::try_from("hop".to_owned()).unwrap();
            capture.request.headers = vec![("host".to_owned(), "b.test".to_owned())];
        }
        project.store.save(&capture).await.unwrap();
    }
    let args = ["trace", "t1", "--service", "a=a", "--service", "b=b"];
    let out = reproit(dir, &[(TRACE_ENV, "1")], &args);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("never ended the request of the trace"), "{}", text(&out));
}

#[tokio::test]
async fn a_few_plans_give_the_same_verdict_with_the_real_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let project = project(dir, "process::app");
    let seeds = seeds();
    for seed in &seeds {
        let mut capture = plan(*seed).capture;
        capture.id = capture_id(*seed);
        project.store.save(&capture).await.unwrap();
    }
    std::thread::scope(|scope| {
        for seed in seeds {
            scope.spawn(move || check(dir, seed));
        }
    });
}
