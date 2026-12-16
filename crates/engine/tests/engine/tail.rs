use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Cipher, Control, Recorder, Redactor, Sink, Store};
use reproit_proxy::Hub;
use reproit_record::{
    Body, EngineMsg, HttpResponse, Kind, Limits, Protocol, Ticks, TraceId, TraceLink,
};

use crate::common::{op, outcome, redis, request, temp_dir};

fn trace(id: &str) -> TraceId {
    TraceId::try_from(id.to_owned()).unwrap()
}

fn link(id: &str) -> TraceLink {
    TraceLink { trace: Some(trace(id)), parent: Some(op("gw")) }
}

fn setup(window: Duration, max_bytes: usize) -> (Arc<Store>, Arc<Recorder>) {
    let dir = temp_dir("tail");
    let store = Arc::new(Store::new(Sink::Local { dir }, Cipher::generate()));
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_tail_capture(window, max_bytes);
    (store, recorder)
}

/// A traced 200 op with a Redis effect and a response of `size` bytes. Returns what the engine
/// asked for.
fn ok_op(recorder: &Recorder, id: &str, trace_id: &str, size: usize, status: u16) -> bool {
    let reply = recorder.start(op(id), request(), link(trace_id));
    let asked = reply == EngineMsg::Ok { capture_response: true };
    let tag = op(id);
    recorder.record(recorder.attribute(Protocol::Redis, Some(&tag)), redis(&["GET"], "v"), false);
    let mut end = outcome(status);
    let body = Body::Text("x".repeat(size));
    end.response = asked.then(|| HttpResponse { status, headers: Vec::new(), body });
    recorder.end(op(id), end, Ticks::default());
    asked
}

#[tokio::test]
async fn traced_success_is_buffered_with_no_write_and_flushed_with_its_effects() {
    let (store, recorder) = setup(Duration::from_secs(60), 1 << 20);
    assert!(ok_op(&recorder, "b1", "t1", 10, 200), "a traced request needs its response");
    recorder.flush().await;
    assert_eq!(recorder.stats().captures, 0);
    assert_eq!(store.list().await.unwrap().len(), 0);

    recorder.flush_trace(&trace("other"));
    recorder.flush().await;
    assert_eq!(store.list().await.unwrap().len(), 0, "another trace flushes nothing");

    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    let ids = store.list().await.unwrap();
    assert_eq!(ids.len(), 1);
    let capture = store.load(&ids[0]).await.unwrap();
    assert_eq!(capture.kind, Kind::Success);
    assert_eq!(capture.trace_id, Some(trace("t1")));
    assert_eq!(capture.parent_op_id, Some(op("gw")));
    assert_eq!(capture.effects.len(), 1);
    assert!(capture.outcome.response.is_some());
    assert_eq!(recorder.stats().sampled_success, 1);

    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    assert_eq!(store.list().await.unwrap().len(), 1, "a flush takes the entries out");
}

#[tokio::test]
async fn only_traced_2xx_ops_are_buffered_and_tail_off_buffers_nothing() {
    let (store, recorder) = setup(Duration::from_secs(60), 1 << 20);
    ok_op(&recorder, "e", "t1", 1, 404);
    recorder.start(op("n"), request(), TraceLink::default());
    recorder.end(op("n"), outcome(200), Ticks::default());
    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    assert_eq!(store.list().await.unwrap().len(), 0);

    let off = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    off.set_tail_capture(Duration::ZERO, 1 << 20);
    assert!(!ok_op(&off, "o", "t1", 1, 200), "tail off asks for no response");
    off.flush_trace(&trace("t1"));
    off.flush().await;
    assert_eq!(store.list().await.unwrap().len(), 0);
}

#[tokio::test]
async fn buffer_stays_under_the_byte_cap_and_drops_oldest_first() {
    let cap = 100 * 1024;
    let (store, recorder) = setup(Duration::from_secs(60), cap);
    for i in 0..200 {
        ok_op(&recorder, &format!("o{i}"), "t1", 10 * 1024, 200);
    }
    ok_op(&recorder, "huge", "t1", cap, 200);
    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    let mut kept = Vec::new();
    let mut bytes = 0;
    for id in store.list().await.unwrap() {
        let capture = store.load(&id).await.unwrap();
        bytes += capture.outcome.response.as_ref().map_or(0, |r| r.body.len());
        kept.push(capture.op_id.to_string());
    }
    assert!(!kept.is_empty() && kept.len() < 10, "{} kept", kept.len());
    assert!(bytes < cap, "{bytes} response bytes kept");
    assert!(!kept.iter().any(|k| k == "huge"), "an entry over the cap is never kept");
    assert!(kept.iter().any(|k| k == "o199"), "the newest entry stays");
    assert!(!kept.iter().any(|k| k == "o0"), "the oldest entry goes first");
}

#[tokio::test]
async fn entries_expire_after_the_window() {
    let (store, recorder) = setup(Duration::from_millis(60), 1 << 20);
    ok_op(&recorder, "old", "t1", 10, 200);
    tokio::time::sleep(Duration::from_millis(150)).await;
    ok_op(&recorder, "new", "t1", 10, 200);
    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    let ids = store.list().await.unwrap();
    assert_eq!(ids.len(), 1, "only the entry inside the window is flushed");
    assert_eq!(store.load(&ids[0]).await.unwrap().op_id, op("new"));
}

#[tokio::test]
async fn failure_in_a_local_sink_leaves_a_flush_marker_that_expires() {
    let dir = temp_dir("marker");
    let store = Arc::new(Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()));
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.start(op("f"), request(), link("t9"));
    recorder.end(op("f"), outcome(500), Ticks::default());
    recorder.flush().await;
    let (now, flushes) = store.trace_flushes(0).await.unwrap();
    assert_eq!(flushes, vec![trace("t9")]);
    assert!(now > 0);
    assert_eq!(store.list().await.unwrap().len(), 1, "the marker is no capture");

    let marker = dir.join(".flush-t9");
    let old = std::time::SystemTime::now() - Duration::from_secs(120);
    std::fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();
    assert_eq!(store.trace_flushes(0).await.unwrap().1.len(), 0, "a stale marker is ignored");
    recorder.start(op("g"), request(), link("t10"));
    recorder.end(op("g"), outcome(500), Ticks::default());
    recorder.flush().await;
    assert!(!marker.exists(), "the next marker write prunes the stale one");
    assert_eq!(store.trace_flushes(0).await.unwrap().1, vec![trace("t10")]);
}

#[tokio::test]
async fn success_capture_and_untraced_failure_leave_no_marker() {
    let (store, recorder) = setup(Duration::from_secs(60), 1 << 20);
    recorder.start(op("f"), request(), TraceLink::default());
    recorder.end(op("f"), outcome(500), Ticks::default());
    ok_op(&recorder, "s", "t1", 1, 200);
    recorder.flush_trace(&trace("t1"));
    recorder.flush().await;
    assert_eq!(store.trace_flushes(0).await.unwrap().1.len(), 0);
}
