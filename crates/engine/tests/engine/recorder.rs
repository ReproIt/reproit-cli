use std::sync::Arc;

use reproit_engine::{Cipher, Control, RecordStats, Recorder, Redactor, Sink, Store};
use reproit_proxy::{Attribution, Hub};
use reproit_record::{Limits, Protocol, Ticks, TraceLink};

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
            ops_started: started,
            crashed: 0,
            ambiguous_by_protocol: by.into_iter().collect(),
        };
        assert_eq!(got, want, "{name}");
    }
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
