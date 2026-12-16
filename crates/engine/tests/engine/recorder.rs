use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Cipher, Control, RecordStats, Recorder, Redactor, Sink, Store};
use reproit_proxy::{Attribution, Hub};
use reproit_record::{Body, HttpResponse, Kind, Limits, Protocol, Ticks, TraceLink};

use crate::common::{capture, http, op, outcome, redis, request, temp_dir};
use Step::{Call, End, Start};

#[derive(Clone, Copy)]
enum Step {
    Start(&'static str),
    End(&'static str, u16),
    /// Attribute a call with this tag, check where it went, and record it there.
    Call(Option<&'static str>, Want),
}

#[derive(Clone, Copy)]
enum Want {
    Op(&'static str),
    Boot,
    Dropped,
}

fn store() -> Arc<Store> {
    Arc::new(Store::new(Sink::Local { dir: temp_dir("rec") }, Cipher::generate()))
}

/// Expected (captures, ambiguous, unattributed, too large, ops started). Sink errors stay 0.
type Stats = (u64, u64, u64, u64, u64);

const CASES: &[(&str, usize, &[Step], Stats)] = &[
    ("untagged before any op is boot", 10, &[Call(None, Want::Boot)], (0, 0, 0, 0, 0)),
    (
        "tagged call goes to its op",
        10,
        &[Start("a"), Start("b"), Call(Some("b"), Want::Op("b")), End("b", 500), End("a", 500)],
        (2, 0, 0, 0, 2),
    ),
    (
        "untagged with one op in flight",
        10,
        &[Start("a"), Call(None, Want::Op("a")), End("a", 503)],
        (1, 0, 0, 0, 1),
    ),
    (
        "unknown tag is unattributed",
        10,
        &[Start("a"), Call(Some("zz"), Want::Dropped), End("a", 200)],
        (0, 0, 1, 0, 1),
    ),
    (
        "untagged with two in flight drops both",
        10,
        &[Start("a"), Start("b"), Call(None, Want::Dropped), End("a", 500), End("b", 500)],
        (0, 2, 0, 0, 2),
    ),
    (
        "untagged between ops is unattributed",
        10,
        &[Start("a"), End("a", 200), Call(None, Want::Dropped)],
        (0, 0, 1, 0, 1),
    ),
    (
        "success writes no capture",
        10,
        &[Start("a"), Call(None, Want::Op("a")), End("a", 404)],
        (0, 0, 0, 0, 1),
    ),
    (
        "over max_effects is too large",
        1,
        &[Start("a"), Call(None, Want::Op("a")), Call(None, Want::Op("a")), End("a", 500)],
        (0, 0, 0, 1, 1),
    ),
];

#[tokio::test]
async fn attribution_follows_the_protocol_rules() {
    for (name, max_effects, steps, want) in CASES {
        let limits = Limits { max_effects: *max_effects, ..Limits::DEFAULT };
        let recorder = Recorder::new(store(), Redactor::new(&[], &[]), limits);
        for step in *steps {
            match *step {
                Start(id) => drop(recorder.start(op(id), request(), TraceLink::default())),
                End(id, status) => drop(recorder.end(op(id), outcome(status), Ticks::default())),
                Call(tag, expect) => {
                    let tag = tag.map(op);
                    let got = recorder.attribute(Protocol::Redis, tag.as_ref());
                    let expect = match expect {
                        Want::Op(id) => Attribution::Op(op(id)),
                        Want::Boot => Attribution::Boot,
                        Want::Dropped => Attribution::Dropped,
                    };
                    assert_eq!(got, expect, "{name}");
                    recorder.record(got, redis(&["GET", "k"], "v"), false);
                }
            }
        }
        recorder.flush().await;
        let got = recorder.stats();
        let (captures, ambiguous, unattributed, large, started) = *want;
        // Each case makes at most one untagged Redis call ambiguous.
        let by = (ambiguous > 0).then_some((Protocol::Redis, 1));
        let want = RecordStats {
            captures,
            dropped_ambiguous: ambiguous,
            dropped_unattributed: unattributed,
            dropped_too_large: large,
            sink_errors: 0,
            evicted: 0,
            ops_started: started,
            crashed: 0,
            suppressed_duplicates: 0,
            ignored_requests: 0,
            sampled_success: 0,
            ambiguous_by_protocol: by.into_iter().collect(),
        };
        assert_eq!(got, want, "{name}");
    }
}

#[tokio::test]
async fn calls_of_an_ignored_request_are_not_unattributed() {
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
    recorder.start(op("a"), request(), TraceLink::default());
    recorder.end(op("a"), outcome(200), Ticks::default());
    let health = reproit_record::HttpRequest { target: "/health".to_owned(), ..request() };
    recorder.start(op("h"), health, TraceLink::default());
    assert_eq!(recorder.attribute(Protocol::Postgres, None), Attribution::Dropped);
    assert_eq!(recorder.attribute(Protocol::Http, Some(&op("h"))), Attribution::Dropped);
    assert_eq!(recorder.stats().dropped_unattributed, 0);
}

#[tokio::test]
async fn saved_capture_holds_boot_support_effects_and_is_redacted() {
    let store = store();
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.record(recorder.attribute(Protocol::Redis, None), redis(&["GET", "boot"], "b"), false);
    recorder.record(Attribution::Dropped, redis(&["HELLO", "3"], "h"), true);
    let mut req = request();
    req.headers.push(("authorization".to_owned(), "Basic abc".to_owned()));
    recorder.start(op("a"), req, TraceLink::default());
    let call = http("http://api/x", &[("cookie", "s=1")], "{\"token\":\"t\"}");
    recorder.record(recorder.attribute(Protocol::Redis, Some(&op("a"))), call, false);
    let ticks = capture(vec![], vec![], vec![]).ticks;
    recorder.end(op("a"), outcome(500), ticks.clone());
    recorder.flush().await;
    let ids = store.list().await.unwrap();
    assert_eq!(ids.len(), 1);
    let saved = store.load(&ids[0]).await.unwrap();
    assert_eq!((saved.boot.len(), saved.support.len(), saved.effects.len()), (1, 1, 1));
    assert_eq!(saved.ticks, ticks);
    let auth = saved.request.headers.iter().find(|(n, _)| n == "authorization").unwrap();
    assert!(auth.1.starts_with("Basic tok_") && !auth.1.contains("abc"), "{auth:?}");
    let json = String::from_utf8(saved.to_json().unwrap()).unwrap();
    assert!(!json.contains("s=1") && !json.contains("\\\"t\\\""), "{json}");
}

/// Recorded values count against `max_ticks`: one value over the limit drops the capture.
#[tokio::test]
async fn recorded_values_over_max_ticks_drop_the_capture() {
    let ticks = capture(vec![], vec![], vec![]).ticks;
    let limits = Limits { max_ticks: ticks.len(), ..Limits::DEFAULT };
    let store = store();
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), limits);
    let mut over = ticks.clone();
    over.values.entry("cache".to_owned()).or_default().push(serde_json::json!(1));
    for (id, ticks) in [("a", ticks), ("b", over)] {
        recorder.start(op(id), request(), TraceLink::default());
        recorder.end(op(id), outcome(500), ticks);
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_too_large), (1, 1));
    assert_eq!(store.list().await.unwrap().len(), 1);
}

/// Ends op `id` with `status` and an optional `captureNow` reason.
fn fail(recorder: &Recorder, id: &str, status: u16, reason: Option<&str>) {
    recorder.start(op(id), request(), TraceLink::default());
    let mut end = outcome(status);
    end.capture_reason = reason.map(str::to_owned);
    recorder.end(op(id), end, Ticks::default());
}

#[tokio::test]
async fn cooldown_writes_one_capture_per_failure_shape() {
    let store = store();
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_cooldown(Duration::from_secs(1));
    fail(&recorder, "a", 500, None);
    // The same shape inside the cooldown is held back and counted.
    fail(&recorder, "b", 500, None);
    // A different status or a different capture reason is a new shape.
    fail(&recorder, "c", 502, None);
    fail(&recorder, "d", 200, Some("total mismatch"));
    fail(&recorder, "e", 200, Some("stock below zero"));
    fail(&recorder, "f", 200, Some("stock below zero"));
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (4, 2));
    // After the cooldown the same shape is captured again.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    fail(&recorder, "g", 500, None);
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (5, 2));
    assert_eq!(store.list().await.unwrap().len(), 5);
}

#[tokio::test]
async fn zero_cooldown_writes_every_failure() {
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_cooldown(Duration::ZERO);
    for id in ["a", "b", "c"] {
        fail(&recorder, id, 500, None);
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (3, 0));
}

/// Ends op `id` with `status`, under the trace `trace`.
fn fail_in_trace(recorder: &Recorder, id: &str, trace: &str) {
    let trace = reproit_record::TraceId::try_from(trace.to_owned()).ok();
    recorder.start(op(id), request(), TraceLink { trace, parent: None });
    recorder.end(op(id), outcome(500), Ticks::default());
}

#[tokio::test]
async fn traced_storm_with_unique_trace_ids_writes_one_capture() {
    // Behind Envoy or OTel every request has its own traceparent, so the trace must not split
    // the storm into one capture per request.
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_cooldown(Duration::from_secs(60));
    for i in 0..100 {
        fail_in_trace(&recorder, &format!("s{i}"), &format!("trace-{i:032x}"));
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (1, 99));
}

#[tokio::test]
async fn cross_service_trace_captures_each_service() {
    // Each service runs its own recorder, so each sees the failure shape for the first time.
    let (gateway, billing) = (store(), store());
    let (g, b) = (
        Recorder::new(Arc::clone(&gateway), Redactor::new(&[], &[]), Limits::DEFAULT),
        Recorder::new(Arc::clone(&billing), Redactor::new(&[], &[]), Limits::DEFAULT),
    );
    for recorder in [&g, &b] {
        recorder.set_cooldown(Duration::from_secs(60));
        fail_in_trace(recorder, "call", "trace-cascade");
        recorder.flush().await;
        assert_eq!(recorder.stats().captures, 1);
    }
    assert_eq!(gateway.list().await.unwrap().len(), 1);
    assert_eq!(billing.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_write_does_not_start_the_cooldown() {
    // A sink folder that is a file, so every write fails.
    let dir = temp_dir("rec-bad");
    std::fs::write(&dir, b"not a folder").unwrap();
    let store = Arc::new(Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()));
    let recorder = Recorder::new(store, Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_cooldown(Duration::from_secs(60));
    fail(&recorder, "a", 500, None);
    recorder.flush().await;
    fail(&recorder, "b", 500, None);
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.sink_errors, stats.suppressed_duplicates), (2, 0));
    std::fs::remove_file(&dir).unwrap();
}

/// Runs only inside the child process that `failing_sink_prints_a_rate_limited_warning` starts.
/// The warning goes to the real stderr, so the parent reads it from a child process.
#[tokio::test]
async fn warn_child_scenario() {
    let Ok(dir) = std::env::var("REPROIT_WARN_CHILD_DIR") else { return };
    std::fs::write(&dir, b"not a folder").unwrap();
    let store = Arc::new(Store::new(Sink::Local { dir: dir.into() }, Cipher::generate()));
    let recorder = Recorder::new(store, Redactor::new(&[], &[]), Limits::DEFAULT);
    for name in ["a", "b", "c"] {
        fail(&recorder, name, 500, None);
        recorder.flush().await;
    }
    assert_eq!(recorder.stats().sink_errors, 3);
}

#[test]
fn failing_sink_prints_a_rate_limited_warning() {
    let dir = temp_dir("rec-warn");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["warn_child_scenario", "--nocapture", "--test-threads=1"])
        .env("REPROIT_WARN_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines: Vec<_> =
        stderr.lines().filter(|l| l.starts_with("reproit: could not save")).collect();
    // Three failures inside one interval print once, and the exit stats count all three.
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(lines[0].contains(" to the local folder: "), "{}", lines[0]);
    std::fs::remove_file(&dir).unwrap();
}

/// Runs only inside the child process that `dropped_captures_print_the_throttled_warning`
/// starts. The runtime has one thread and never yields, so no write task runs and the queue fills.
#[tokio::test]
async fn drop_child_scenario() {
    let Ok(dir) = std::env::var("REPROIT_DROP_CHILD_DIR") else { return };
    let store = Arc::new(Store::new(Sink::Local { dir: dir.into() }, Cipher::generate()));
    let recorder = Arc::new(Recorder::new(store, Redactor::new(&[], &[]), Limits::DEFAULT));
    for n in 0..70 {
        fail(&recorder, &format!("q{n}"), 500, None);
    }
    assert_eq!(recorder.stats().sink_errors, 6);
    // A thread without a runtime cannot spawn the write, so the capture is dropped too.
    let other = Arc::clone(&recorder);
    std::thread::spawn(move || fail(&other, "nort", 500, None)).join().unwrap();
    assert_eq!(recorder.stats().sink_errors, 7);
    recorder.flush().await;
}

#[test]
fn dropped_captures_print_the_throttled_warning() {
    let dir = temp_dir("rec-drop");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["drop_child_scenario", "--nocapture", "--test-threads=1"])
        .env("REPROIT_DROP_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines: Vec<_> =
        stderr.lines().filter(|l| l.starts_with("reproit: could not save")).collect();
    // Seven drops inside one interval print once, with the reason of the first.
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(lines[0].contains("the write queue is full"), "{}", lines[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ops_in_flight_hold_a_bounded_number_of_body_bytes() {
    // A 100 byte body limit gives a 12,800 byte budget for all ops in flight.
    let limits = Limits { max_body_bytes: 100, ..Limits::DEFAULT };
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), limits);
    let reply = "x".repeat(100);
    // Each effect holds 103 body bytes ("GET" and the reply), so 124 ops fill the budget.
    for n in 0..124 {
        let id = format!("op{n}");
        recorder.start(op(&id), request(), TraceLink::default());
        let tag = op(&id);
        recorder.record(
            recorder.attribute(Protocol::Redis, Some(&tag)),
            redis(&["GET"], &reply),
            false,
        );
    }
    // The budget is full: a further effect makes its op too large.
    recorder.start(op("over"), request(), TraceLink::default());
    let tag = op("over");
    recorder.record(
        recorder.attribute(Protocol::Redis, Some(&tag)),
        redis(&["GET"], &reply),
        false,
    );
    recorder.end(op("over"), outcome(500), Ticks::default());
    // An op that ends frees its bytes, so the next op fits again.
    recorder.end(op("op0"), outcome(500), Ticks::default());
    recorder.start(op("next"), request(), TraceLink::default());
    let tag = op("next");
    recorder.record(
        recorder.attribute(Protocol::Redis, Some(&tag)),
        redis(&["GET"], &reply),
        false,
    );
    recorder.end(op("next"), outcome(500), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_too_large), (2, 1));
}

fn with_health_ignored(recorder: &Recorder) {
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
}

fn on_path(target: &str) -> reproit_record::HttpRequest {
    reproit_record::HttpRequest { target: target.to_owned(), ..request() }
}

#[tokio::test]
async fn ignored_path_opens_no_op_and_writes_no_capture() {
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    with_health_ignored(&recorder);
    for target in ["/health", "/health?deep=1"] {
        recorder.start(op("h"), on_path(target), TraceLink::default());
        recorder.end(op("h"), outcome(500), Ticks::default());
    }
    recorder.start(op("c"), on_path("/checkout"), TraceLink::default());
    recorder.end(op("c"), outcome(500), Ticks::default());
    // Only an exact path matches.
    recorder.start(op("d"), on_path("/health/deep"), TraceLink::default());
    recorder.end(op("d"), outcome(500), Ticks::default());
    recorder.flush().await;
    let want =
        RecordStats { captures: 2, ops_started: 2, ignored_requests: 2, ..Default::default() };
    assert_eq!(recorder.stats(), want);
}

#[tokio::test]
async fn ignored_probe_in_flight_does_not_make_a_call_ambiguous() {
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    with_health_ignored(&recorder);
    recorder.start(op("a"), on_path("/checkout"), TraceLink::default());
    recorder.start(op("h"), on_path("/health"), TraceLink::default());
    let got = recorder.attribute(Protocol::Redis, None);
    assert_eq!(got, Attribution::Op(op("a")));
    recorder.record(got, redis(&["GET", "k"], "v"), false);
    recorder.end(op("a"), outcome(500), Ticks::default());
    recorder.end(op("h"), outcome(200), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_ambiguous, stats.ignored_requests), (1, 0, 1));
}

/// One 2xx request to `target`, with the response when the engine asked for it.
fn ok_request(recorder: &Recorder, id: &str, target: &str, body: &str) -> bool {
    let reply = recorder.start(op(id), on_path(target), TraceLink::default());
    let asked = reply == reproit_record::EngineMsg::Ok { capture_response: true };
    let mut end = outcome(200);
    let headers = vec![("x-api-key".to_owned(), "key-1234567890".to_owned())];
    end.response =
        asked.then(|| HttpResponse { status: 200, headers, body: Body::Text(body.into()) });
    recorder.end(op(id), end, Ticks::default());
    asked
}

#[tokio::test]
async fn sampling_off_asks_for_no_response_and_writes_no_success() {
    let recorder = Recorder::new(store(), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_sample_success(Duration::ZERO);
    assert!(!ok_request(&recorder, "a", "/orders", "{}"));
    recorder.flush().await;
    assert_eq!(recorder.stats().captures, 0);
}

#[tokio::test]
async fn sampling_writes_one_redacted_success_per_route() {
    let store = store();
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_sample_success(Duration::from_secs(60));
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
    let body = r#"{"total":5,"password":"hunter2hunter2","note":"Bearer abcdef1234567890"}"#;
    for i in 0..50 {
        let asked = ok_request(&recorder, &format!("a{i}"), "/orders?page=1", body);
        assert_eq!(asked, i == 0, "only a route without a sample asks for the response");
    }
    assert!(ok_request(&recorder, "b", "/carts", "{}"));
    assert!(!ok_request(&recorder, "h", "/health", "{}"));
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.sampled_success, stats.ops_started), (2, 2, 51));
    let mut kept = Vec::new();
    for id in store.list().await.unwrap() {
        kept.push(store.load(&id).await.unwrap());
    }
    assert!(kept.iter().all(|c| c.kind == Kind::Success));
    let orders = kept.iter().find(|c| c.request.target.starts_with("/orders")).unwrap();
    let json = String::from_utf8(orders.to_json().unwrap()).unwrap();
    let response = orders.outcome.response.as_ref().unwrap();
    assert!(matches!(&response.body, Body::Text(t) if t.contains("\"total\":5")), "{json}");
    for secret in ["hunter2hunter2", "abcdef1234567890", "key-1234567890"] {
        assert!(!json.contains(secret), "{secret} leaked: {json}");
    }
}
