//! Unit tests of `reproit::job` against the fake control server.

mod child;
mod common;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use child::{child, child_output, in_child};
use common::{Frames, fake, frames_of, record_ok};
use reproit::JobMeta;
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// Returns its input, so the response in `end` shows what the handler got.
async fn echo(payload: Value, meta: JobMeta) -> Result<Value, std::io::Error> {
    if payload["assert"] == true {
        reproit::assert(false, "negative balance");
    }
    assert!(payload["panic"] != true, "boom");
    if payload["fail"] == true {
        return Err(std::io::Error::other("nope"));
    }
    Ok(json!({"got": payload, "meta": meta, "op": reproit::op_header().map(|h| h.1)}))
}

/// The `start` of the job `name` and the outcome in its `end`.
async fn op_of(frames: &Frames, name: &str, ends: usize) -> (Value, Value) {
    let ends = frames_of(frames, "end", ends).await;
    let starts = frames_of(frames, "start", 1).await;
    let target = format!("/{name}");
    let start = starts.into_iter().find(|s| s["req"]["target"] == target).unwrap();
    let end = ends.into_iter().find(|e| e["op"] == start["op"]).unwrap();
    (start, end["outcome"].clone())
}

fn result_of(outcome: &Value) -> Value {
    serde_json::from_str(outcome["response"]["body"]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn record_sends_metadata_outcomes_and_the_result_only_when_asked() {
    // The engine asks for the response of every job but `quiet`.
    let (addr, frames) = fake(|f| {
        let asked = f["req"]["target"] != "/quiet";
        record_ok(f).map(|_| json!({"t": "ok", "capture_response": asked}))
    })
    .await;
    child("child_record", &addr, &[("REPROIT_MODE", "record")]).await;

    let (start, outcome) = op_of(&frames, "mail", 9).await;
    let req = json!({"method": "JOB", "target": "/mail",
        "headers": [["attempt", "2"], ["id", "7"]], "body": {"text": "{\"to\":\"a\"}"}});
    assert_eq!(start["req"], req);
    assert_eq!((&outcome["status"], &outcome["error"]), (&json!(200), &Value::Null));
    assert_eq!(
        (&outcome["response"]["status"], &outcome["response"]["headers"]),
        (&json!(200), &json!([]))
    );
    assert_eq!(result_of(&outcome)["meta"], json!({"attempt": "2", "id": "7"}));
    assert_eq!(result_of(&outcome)["op"], start["op"]);

    let (start, outcome) = op_of(&frames, "quiet", 9).await;
    assert_eq!(start["req"]["headers"], json!([]));
    assert_eq!(outcome, json!({"status": 200, "error": null}));
    let (_, outcome) = op_of(&frames, "asserts", 9).await;
    assert_eq!(outcome["capture_reason"], "negative balance");
    let (_, outcome) = op_of(&frames, "fails", 9).await;
    let kind = std::any::type_name::<std::io::Error>();
    let error = json!({"kind": kind, "message": "nope", "frame": null});
    assert_eq!(outcome, json!({"status": 500, "error": error}));
    // A panic has the identity that the layer gives it, also in the job around it.
    for name in ["panics", "outer"] {
        let (_, outcome) = op_of(&frames, name, 9).await;
        let error = &outcome["error"];
        assert_eq!(
            (&outcome["status"], &error["kind"], &error["message"]),
            (&json!(500), &json!("panic"), &json!("boom")),
            "{name}"
        );
        assert!(error["frame"].as_str().unwrap().contains("tests/job.rs:"), "{error}");
    }
    let (_, outcome) = op_of(&frames, "unit", 9).await;
    assert_eq!(outcome["response"]["body"], json!({"text": "null"}));
    for name in ["unserializable", "huge"] {
        let (_, outcome) = op_of(&frames, name, 9).await;
        assert_eq!(outcome, json!({"status": 200, "error": null}), "{name}");
    }
}

#[tokio::test]
async fn child_record() {
    if !in_child() {
        return;
    }
    let mail = reproit::job("mail", echo);
    let ran = mail.run(json!({"to": "a"}), [("id", "7"), ("attempt", "2")]);
    assert_eq!(ran.await.unwrap()["got"], json!({"to": "a"}));
    reproit::job("quiet", echo).run(json!({}), []).await.unwrap();
    reproit::job("asserts", echo).run(json!({"assert": true}), []).await.unwrap();
    let err = reproit::job("fails", echo).run(json!({"fail": true}), []).await.unwrap_err();
    assert_eq!(err.to_string(), "nope");

    // The app sees the same panic, through both jobs.
    let inner = Arc::new(reproit::job("panics", echo));
    let outer = reproit::job("outer", move |p: Value, _| {
        let inner = inner.clone();
        async move { inner.run(p, []).await }
    });
    let panic = tokio::spawn(async move { outer.run(json!({"panic": true}), []).await });
    assert_eq!(panic.await.unwrap_err().into_panic().downcast_ref::<&str>(), Some(&"boom"));

    let unit = reproit::job("unit", |(), _| async { Ok::<_, Infallible>(()) });
    assert_eq!(unit.run((), []).await, Ok(()));
    let tuple_keys = |(), _| async { Ok::<_, Infallible>(BTreeMap::from([((1, 2), 3)])) };
    assert_eq!(reproit::job("unserializable", tuple_keys).run((), []).await.unwrap().len(), 1);
    let huge = |(), _| async { Ok::<_, Infallible>("x".repeat(4 << 20)) };
    assert_eq!(reproit::job("huge", huge).run((), []).await.unwrap().len(), 4 << 20);
    // Payload plus metadata over 4 MiB runs with an op that writes no capture.
    let note = "x".repeat(4 << 20);
    let big = reproit::job("big", echo).run(json!({}), [("note", note.as_str())]).await;
    assert!(big.unwrap()["op"].is_string());
    // Record mode does nothing here.
    unit.replay().await;
}

#[tokio::test]
async fn concurrent_jobs_have_separate_ops() {
    let (addr, frames) = fake(record_ok).await;
    child("child_concurrent", &addr, &[("REPROIT_MODE", "record")]).await;
    let starts = frames_of(&frames, "start", 2).await;
    let ends = frames_of(&frames, "end", 2).await;
    assert_ne!(starts[0]["op"], starts[1]["op"]);
    for start in starts {
        let end = ends.iter().find(|e| e["op"] == start["op"]).unwrap();
        // Each op keeps the reason that its own handler set.
        assert_eq!(end["outcome"]["capture_reason"], start["req"]["headers"][0][1]);
    }
}

#[tokio::test]
async fn child_concurrent() {
    if !in_child() {
        return;
    }
    // Both handlers are open at the same time, because each waits for the other.
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let job = Arc::new(reproit::job("charge", move |(), meta: JobMeta| {
        let both = both.clone();
        async move {
            let op = reproit::op_header();
            both.wait().await;
            reproit::capture_now(&meta["id"]);
            assert_eq!(reproit::op_header(), op);
            Ok::<_, Infallible>(())
        }
    }));
    let spawn = |id: &'static str| {
        let job = job.clone();
        tokio::spawn(async move { job.run((), [("id", id)]).await })
    };
    let (a, b) = (spawn("a"), spawn("b"));
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
}

/// A job that a timeout drops must send `end`, or its op stays in flight for good. A drop in the
/// middle of a large frame must not leave half a line on the connection of all jobs.
#[tokio::test]
async fn a_dropped_job_ends_its_op_and_keeps_the_connection() {
    let (addr, frames) = fake(record_ok).await;
    child("child_dropped", &addr, &[("REPROIT_MODE", "record")]).await;
    let (_, outcome) = op_of(&frames, "hangs", 1).await;
    assert_eq!((&outcome["status"], &outcome["error"]["kind"]), (&json!(500), &json!("cancelled")));
    let (_, outcome) = op_of(&frames, "last", 2).await;
    assert_eq!(outcome["status"], 200);
    let all = frames.lock().unwrap().clone();
    let of = |t: &str| all.iter().filter(|f| f["t"] == t).count();
    assert_eq!((of("hello"), of("start")), (1, of("end")), "one connection, no open op");
}

#[tokio::test]
async fn child_dropped() {
    if !in_child() {
        return;
    }
    let hangs = reproit::job("hangs", |_: Value, _| std::future::pending::<Result<(), String>>());
    let wait = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(wait, hangs.run(json!(1), [])).await.is_err());
    let big = json!("x".repeat(3 << 20));
    for micros in (0..40).map(|i| i * 500) {
        let wait = std::time::Duration::from_micros(micros);
        assert!(tokio::time::timeout(wait, hangs.run(big.clone(), [])).await.is_err());
    }
    reproit::job("last", echo).run(json!({}), []).await.unwrap();
    // The ends of dropped jobs go out in the background.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
}

/// A fake engine that replays the job with `ticks` as its reply to `start`.
async fn engine(ticks: Value) -> (String, Frames) {
    fake(move |f| Some(if f["t"] == "start" { ticks.clone() } else { json!({"t": "ok"}) })).await
}

const REPLAY: [(&str, &str); 3] =
    [("REPROIT_MODE", "replay"), ("REPROIT_REPLAY_JOB", "mail"), ("REPROIT_REPLAY_OP", "op-7")];

fn ticks(payload: &Value) -> Value {
    json!({"t": "ticks", "ticks": {}, "payload": {"text": payload.to_string()},
           "metadata": [["id", "7"]]})
}

#[tokio::test]
async fn replay_runs_the_recorded_job_once_and_exits_zero() {
    for flag in ["ok", "fail", "panic"] {
        let (addr, frames) = engine(ticks(&json!({flag: true}))).await;
        let out = child_output("child_replay", &addr, &REPLAY).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{flag}: {stderr}");
        let starts = frames_of(&frames, "start", 1).await;
        let ends = frames_of(&frames, "end", 1).await;
        assert_eq!((starts.len(), ends.len()), (1, 1), "{flag}");
        assert_eq!(
            (&starts[0]["op"], &starts[0]["req"]["target"]),
            (&json!("op-7"), &json!("/mail"))
        );
        let outcome = &ends[0]["outcome"];
        if flag == "ok" {
            let result = result_of(outcome);
            assert_eq!(
                (&result["got"], &result["meta"]),
                (&json!({"ok": true}), &json!({"id": "7"}))
            );
        } else {
            let kind =
                if flag == "panic" { "panic" } else { std::any::type_name::<std::io::Error>() };
            assert_eq!(
                (&outcome["status"], &outcome["error"]["kind"]),
                (&json!(500), &json!(kind))
            );
        }
    }
}

#[tokio::test]
async fn child_replay() {
    if !in_child() {
        return;
    }
    reproit::job("other", echo).replay().await;
    reproit::job("mail", echo).replay().await;
    panic!("replay of the recorded job must exit");
}

#[tokio::test]
async fn replay_of_another_name_does_nothing() {
    let (addr, frames) = engine(ticks(&json!({}))).await;
    child("child_other_name", &addr, &REPLAY).await;
    assert!(frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn child_other_name() {
    if in_child() {
        reproit::job("other", echo).replay().await;
    }
}

#[tokio::test]
async fn replay_without_usable_ticks_exits_one() {
    let bad_payload = json!({"t": "ticks", "ticks": {}, "payload": {"text": "not json"}});
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
    let (error, _) = engine(json!({"t": "error"})).await;
    let (bad, frames) = engine(bad_payload).await;
    let none = "replay has no recorded data for this request. Run it with \"reproit <id>\".";
    for (addr, why) in [(closed, none), (error, none), (bad, "bad payload")] {
        let out = child_output("child_replay", &addr, &REPLAY).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(&format!("reproit: replay of job mail: {why}")), "{stderr}");
    }
    assert!(!frames.lock().unwrap().iter().any(|f| f["t"] == "end"), "the handler never ran");
}

/// A script that calls the job directly needs no `replay` call.
#[tokio::test]
async fn run_replays_the_recorded_input_on_the_first_call() {
    let (addr, frames) = engine(ticks(&json!({"to": "rec"}))).await;
    child("child_run_replay", &addr, &REPLAY).await;
    assert_eq!(frames_of(&frames, "start", 1).await.len(), 1);
    let ends = frames_of(&frames, "end", 1).await;
    assert_eq!(result_of(&ends[0]["outcome"])["got"], json!({"to": "rec"}));
}

#[tokio::test]
async fn child_run_replay() {
    if !in_child() {
        return;
    }
    let job = reproit::job("mail", echo);
    let first = job.run(json!({"to": "live"}), []).await.unwrap();
    assert_eq!((&first["got"], &first["meta"]), (&json!({"to": "rec"}), &json!({"id": "7"})));
    let second = job.run(json!({"to": "live"}), []).await.unwrap();
    assert_eq!(second["got"], json!({"to": "live"}), "only the first call replays");
    job.replay().await;
}
