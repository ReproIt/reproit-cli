use std::sync::Arc;

use reproit_engine::{Cipher, Control, RecordStats, Recorder, Redactor, Sink, Store};
use reproit_proxy::{Attribution, Hub};
use reproit_record::{Limits, Protocol, SkipReason, Ticks, TraceLink};

use crate::common::{
    capture, fail, http, local_store, op, outcome, recorder, recorder_over, redis, request,
    request_to, temp_dir,
};
use Step::{Call, End, Skip, Start};

#[derive(Clone, Copy)]
enum Step {
    Start(&'static str),
    Skip(&'static str),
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
    // An upload over the body limit. Without its own op, its calls went to the other request.
    (
        "tagged call of a skipped op stays out of the other op",
        10,
        &[Start("a"), Skip("b"), Call(Some("b"), Want::Op("b")), End("b", 200), End("a", 500)],
        (1, 0, 0, 0, 2),
    ),
    (
        "untagged call beside a skipped op drops the other op",
        10,
        &[Start("a"), Skip("b"), Call(None, Want::Dropped), End("b", 200), End("a", 500)],
        (0, 1, 0, 0, 2),
    ),
    (
        "a failed skipped op is counted as too large",
        10,
        &[Skip("a"), Call(None, Want::Op("a")), End("a", 500)],
        (0, 0, 0, 1, 1),
    ),
];

#[tokio::test]
async fn attribution_follows_the_protocol_rules() {
    for (name, max_effects, steps, want) in CASES {
        let limits = Limits { max_effects: *max_effects, ..Limits::DEFAULT };
        let recorder = Recorder::new(local_store("rec"), Redactor::new(&[], &[]), limits);
        for step in *steps {
            match *step {
                Start(id) => drop(recorder.start(op(id), request(), TraceLink::default())),
                Skip(id) => drop(recorder.skip(op(id), "/up", SkipReason::TooLarge)),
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
            ops_started: started,
            ambiguous_by_protocol: by.into_iter().collect(),
            ..RecordStats::default()
        };
        assert_eq!(got, want, "{name}");
    }
}

#[tokio::test]
async fn calls_of_an_ignored_request_are_not_unattributed() {
    let recorder = recorder();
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
    let store = local_store("rec");
    let recorder = recorder_over(&store);
    recorder.record(recorder.attribute(Protocol::Redis, None), redis(&["GET", "boot"], "b"), false);
    recorder.record(Attribution::Dropped, redis(&["HELLO", "3"], "h"), true);
    let mut req = request();
    req.headers.push(("authorization".to_owned(), "Basic xyz".to_owned()));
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
    assert!(auth.1.starts_with("Basic tok_") && !auth.1.contains("xyz"), "{auth:?}");
    let json = String::from_utf8(saved.to_json().unwrap()).unwrap();
    assert!(!json.contains("s=1") && !json.contains("\\\"t\\\""), "{json}");
}

/// Recorded values count against `max_ticks`: one value over the limit drops the capture.
#[tokio::test]
async fn recorded_values_over_max_ticks_drop_the_capture() {
    let ticks = capture(vec![], vec![], vec![]).ticks;
    let limits = Limits { max_ticks: ticks.len(), ..Limits::DEFAULT };
    let store = local_store("rec");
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

/// Runs only inside the child process that `failing_sink_prints_a_rate_limited_warning` starts.
/// The warning goes to the real stderr, so the parent reads it from a child process.
#[tokio::test]
async fn warn_child_scenario() {
    let Ok(dir) = std::env::var("REPROIT_WARN_CHILD_DIR") else { return };
    std::fs::write(&dir, b"not a folder").unwrap();
    let store = Arc::new(Store::new(Sink::Local { dir: dir.into() }, Cipher::generate()));
    let recorder = recorder_over(&store);
    for name in ["a", "b", "c"] {
        fail(&recorder, name, 500, None);
        recorder.flush().await;
    }
    assert_eq!(recorder.stats().sink_errors, 3);
}

/// Runs `scenario` in a child process and returns its warning lines.
fn child_warnings(scenario: &str, env: &str, dir: &std::path::Path) -> Vec<String> {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([scenario, "--nocapture", "--test-threads=1"])
        .env(env, dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines = stderr.lines().filter(|l| l.starts_with("reproit: could not save"));
    lines.map(str::to_owned).collect()
}

#[test]
fn failing_sink_prints_a_rate_limited_warning() {
    let dir = temp_dir("rec-warn");
    let lines = child_warnings("warn_child_scenario", "REPROIT_WARN_CHILD_DIR", &dir);
    // Three failures inside one interval print once, and the exit stats count all three.
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(" to the local folder: "), "{}", lines[0]);
    std::fs::remove_file(&dir).unwrap();
}

/// Runs only inside the child process that `dropped_captures_print_the_throttled_warning`
/// starts. The runtime has one thread and never yields, so no write task runs and the queue fills.
#[tokio::test]
async fn drop_child_scenario() {
    let Ok(dir) = std::env::var("REPROIT_DROP_CHILD_DIR") else { return };
    let store = Arc::new(Store::new(Sink::Local { dir: dir.into() }, Cipher::generate()));
    let recorder = recorder_over(&store);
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
    let lines = child_warnings("drop_child_scenario", "REPROIT_DROP_CHILD_DIR", &dir);
    // Seven drops inside one interval print once, with the reason of the first.
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("the write queue is full"), "{}", lines[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ops_in_flight_hold_a_bounded_number_of_body_bytes() {
    // A 100 byte body limit gives a 12,800 byte budget for all ops in flight.
    let limits = Limits { max_body_bytes: 100, ..Limits::DEFAULT };
    let recorder = Recorder::new(local_store("rec"), Redactor::new(&[], &[]), limits);
    let reply = "x".repeat(100);
    // Each effect holds 103 body bytes ("GET" and the reply), so 124 ops fill the budget.
    let effect = |id: &str| {
        recorder.start(op(id), request(), TraceLink::default());
        let attribution = recorder.attribute(Protocol::Redis, Some(&op(id)));
        recorder.record(attribution, redis(&["GET"], &reply), false);
    };
    for n in 0..124 {
        effect(&format!("op{n}"));
    }
    // The budget is full: a further effect makes its op too large.
    effect("over");
    recorder.end(op("over"), outcome(500), Ticks::default());
    // An op that ends frees its bytes, so the next op fits again.
    recorder.end(op("op0"), outcome(500), Ticks::default());
    effect("next");
    recorder.end(op("next"), outcome(500), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_too_large), (2, 1));
}

#[tokio::test]
async fn ignored_path_opens_no_op_and_writes_no_capture() {
    let recorder = recorder();
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
    for target in ["/health", "/health?deep=1"] {
        recorder.start(op("h"), request_to(target), TraceLink::default());
        recorder.end(op("h"), outcome(500), Ticks::default());
    }
    recorder.skip(op("h"), "/health?deep=1", SkipReason::TooLarge);
    recorder.end(op("h"), outcome(500), Ticks::default());
    recorder.start(op("c"), request_to("/checkout"), TraceLink::default());
    recorder.end(op("c"), outcome(500), Ticks::default());
    // Only an exact path matches.
    recorder.start(op("d"), request_to("/health/deep"), TraceLink::default());
    recorder.end(op("d"), outcome(500), Ticks::default());
    recorder.flush().await;
    let want =
        RecordStats { captures: 2, ops_started: 2, ignored_requests: 3, ..Default::default() };
    assert_eq!(recorder.stats(), want);
}

#[tokio::test]
async fn an_untagged_call_beside_an_ignored_request_goes_to_no_op() {
    let recorder = recorder();
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
    recorder.start(op("a"), request_to("/checkout"), TraceLink::default());
    recorder.start(op("h"), request_to("/health"), TraceLink::default());
    // A tagged call is safe. An untagged one can be from the probe, so `a` must not get it.
    let got = recorder.attribute(Protocol::Redis, Some(&op("a")));
    assert_eq!(got, Attribution::Op(op("a")));
    recorder.record(got, redis(&["GET", "k"], "v"), false);
    assert_eq!(recorder.attribute(Protocol::Redis, None), Attribution::Dropped);
    recorder.end(op("a"), outcome(500), Ticks::default());
    recorder.end(op("h"), outcome(200), Ticks::default());
    // With no probe in flight, the only op gets it.
    recorder.start(op("b"), request_to("/checkout"), TraceLink::default());
    assert_eq!(recorder.attribute(Protocol::Redis, None), Attribution::Op(op("b")));
    recorder.end(op("b"), outcome(200), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_ambiguous, stats.ignored_requests), (0, 1, 1));
}

#[tokio::test]
async fn a_released_call_does_not_hold_a_closed_op_for_its_reply() {
    let recorder = recorder();
    recorder.start(op("a"), request(), TraceLink::default());
    let attribution = recorder.attribute(Protocol::Http, Some(&op("a")));
    recorder.release(attribution);
    let started = std::time::Instant::now();
    recorder.closed(vec![op("a")]).await;
    // The crash wait for open replies is 1 s. A released call must not cost it.
    assert!(started.elapsed() < std::time::Duration::from_millis(500), "{:?}", started.elapsed());
    recorder.flush().await;
    assert_eq!(recorder.stats().crashed, 1);
}

/// A request answers 200, then `reproit proxy` passes SIGTERM to the app, which ends before
/// its shim sends `end`. The open op must not become a `process_crashed` failure capture.
#[tokio::test]
async fn an_op_open_after_a_stop_signal_is_dropped_not_a_crash() {
    let recorder = recorder();
    recorder.start(op("a"), request(), TraceLink::default());
    recorder.stopping();
    recorder.closed(vec![op("a")]).await;
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.crashed, stats.dropped_at_stop), (0, 0, 1));
}

#[tokio::test]
async fn an_op_that_ran_while_a_proxy_stopped_recording_writes_no_capture() {
    let recorder = recorder();
    recorder.start(op("a"), request(), TraceLink::default());
    recorder.start(op("b"), request(), TraceLink::default());
    recorder.lost();
    recorder.start(op("c"), request(), TraceLink::default());
    for (id, status) in [("a", 500), ("b", 200), ("c", 500)] {
        recorder.end(op(id), outcome(status), Ticks::default());
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_incomplete, stats.dropped_too_large), (1, 1, 0));
}

#[tokio::test]
async fn a_call_released_as_lost_drops_only_its_op() {
    let recorder = recorder();
    recorder.start(op("a"), request(), TraceLink::default());
    recorder.start(op("b"), request(), TraceLink::default());
    let lost = recorder.attribute(Protocol::Http, Some(&op("a")));
    let kept = recorder.attribute(Protocol::Redis, Some(&op("b")));
    recorder.release_lost(lost);
    recorder.record(kept, redis(&["GET", "k"], "v"), false);
    recorder.end(op("a"), outcome(500), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_incomplete), (0, 1));
    recorder.end(op("b"), outcome(500), Ticks::default());
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_incomplete), (1, 1));
}
