//! Values that the app's own `Serialize` or `Display` makes hostile: they panic, fail, or are
//! deeper than a capture can hold. The live request never changes, and the capture stays.

mod child;
mod common;

use std::collections::BTreeMap;
use std::panic::panic_any;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::routing::get;
use child::{child, in_child};
use common::{fake, frames_of, record_ok};
use reproit::{Mode, ReproitLayer};
use reproit_engine::{Cipher, Control, Recorder, Redactor, Replayer, Sink, Store, serve_control};
use reproit_record::{Capture, Limits};
use serde::ser::{Error as _, SerializeSeq as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// `Deep(n)` is `n` arrays around `0`. It serializes by recursion, as a user type does.
struct Deep(usize);

impl Serialize for Deep {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let Some(inner) = self.0.checked_sub(1) else { return to.serialize_u8(0) };
        let mut seq = to.serialize_seq(Some(1))?;
        seq.serialize_element(&Deep(inner))?;
        seq.end()
    }
}

impl<'de> Deserialize<'de> for Deep {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let mut at = &Value::deserialize(from)?;
        let mut depth = 0;
        while let Some(inner) = at.get(0) {
            (at, depth) = (inner, depth + 1);
        }
        Ok(Deep(depth))
    }
}

/// A panic payload whose `Drop` panics too.
struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        panic!("drop of the payload");
    }
}

#[derive(Debug, PartialEq, Deserialize)]
struct Trap(String);

impl Serialize for Trap {
    fn serialize<S: Serializer>(&self, _to: S) -> Result<S::Ok, S::Error> {
        match self.0.as_str() {
            "panic" => panic!("serialize of the app"),
            "bomb" => panic_any(Bomb),
            _ => Err(S::Error::custom("no")),
        }
    }
}

/// What the app gets from each read, so that a change of a value shows.
async fn hostile() -> String {
    let traps = ["panic", "bomb", "error"]
        .map(|kind| reproit::record_value("trap", || Trap(kind.to_owned())).0);
    let depths = [99, 100, 101, 200, 100_000]
        .map(|n| reproit::record_value("deep", || Deep(n)).0.to_string());
    let wide = reproit::record_value("wide", || u128::MAX);
    let edges = reproit::record_value("edges", || (i64::MIN, u64::MAX, "[{\"".repeat(200)));
    let claims = reproit::verify_auth("t", |_| Ok::<_, ()>(Claims(Trap("panic".to_owned()))));
    let claims = claims.map(|c| c.0.0).unwrap_or_default();
    format!("{} {} {wide} {} {claims}", traps.join(","), depths.join(","), edges.2.len())
}

#[derive(Serialize, Deserialize)]
struct Claims(Trap);

fn app(addr: &str, mode: Mode) -> Router {
    Router::new().route("/r", get(hostile)).layer(ReproitLayer::new(addr, mode))
}

async fn call(app: &Router) -> (u16, String) {
    call_as(app, "op1").await
}

async fn call_as(app: &Router, op: &str) -> (u16, String) {
    let request = Request::get("/r").header("x-reproit-op", op).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn live_answer() -> String {
    format!("panic,bomb,error 99,100,101,200,100000 {} 600 panic", u128::MAX)
}

fn nested(depth: usize) -> Value {
    (0..depth).fold(json!(0), |inner, _| json!([inner]))
}

fn not_recorded(why: &str) -> Value {
    json!({"reproit_unrecorded": why})
}

#[tokio::test]
async fn record_marks_each_value_that_it_cannot_hold_and_keeps_the_app_value() {
    let (addr, frames) = fake(record_ok).await;
    assert_eq!(call(&app(&addr, Mode::Record)).await, (200, live_answer()));
    let end = frames_of(&frames, "end", 1).await.remove(0);
    let ticks = &end["ticks"];
    let panicked = not_recorded("its Serialize panicked");
    let inexact = not_recorded("it has no exact JSON form");
    let deep = not_recorded("it is nested deeper than 100 levels");
    assert_eq!(ticks["values"]["trap"], json!([panicked, panicked, inexact]));
    assert_eq!(ticks["values"]["deep"], json!([nested(99), nested(100), deep, deep, deep]));
    assert_eq!(ticks["values"]["wide"], json!([inexact]));
    assert_eq!(ticks["values"]["edges"][0][0], json!(i64::MIN));
    assert_eq!(ticks["values"]["edges"][0][1], json!(u64::MAX));
    assert_eq!(ticks["auth"], json!([null]));
    assert_eq!(end["outcome"], json!({"status": 200, "error": null}));
}

/// Through the real engine: the frame is read, the capture is written and reads back, and a
/// replay that needs a missing value cannot look like a fix.
#[tokio::test]
async fn the_engine_keeps_the_capture_and_replay_reports_the_missing_values() {
    let dir = std::env::temp_dir().join(format!("reproit-values-{}", std::process::id()));
    let store = Arc::new(Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()));
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    let addr = serve(recorder.clone()).await;
    let failing = Router::new()
        .route(
            "/r",
            get(|| async {
                let _ = hostile().await;
                reproit::capture_now("bug");
            }),
        )
        .layer(ReproitLayer::new(&addr, Mode::Record));
    assert_eq!(call(&failing).await.0, 200);
    for _ in 0..200 {
        if recorder.stats().captures == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    recorder.flush().await;
    let capture: Capture = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(capture.ticks.values["deep"][1], nested(100));
    assert!(Capture::from_json(&capture.to_json().unwrap()).is_ok());

    let op = capture.op_id.as_str().to_owned();
    let replay = serve(Replayer::new(capture, BTreeMap::new())).await;
    let (addr, frames) = relay(replay).await;
    // The fixed app: it does not call `capture_now`. Claims that were not recorded fail closed.
    let without_claims = live_answer().trim_end_matches("panic").to_owned();
    assert_eq!(call_as(&app(&addr, Mode::Replay), &op).await, (200, without_claims));
    let end = frames_of(&frames, "end", 1).await.remove(0);
    assert!(end["outcome"].get("capture_reason").is_none(), "{end}");
    let reason = end["outcome"]["unrecorded"].as_str().unwrap();
    assert!(reason.contains("\"trap\" was not recorded"), "{reason}");
}

async fn serve(control: Arc<dyn Control>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(serve_control(listener, control));
    addr
}

/// A proxy in front of `engine` that keeps the frames of the app.
async fn relay(engine: String) -> (String, common::Frames) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let frames = common::Frames::default();
    let seen = frames.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let app = listener.accept().await.unwrap().0;
        let server = tokio::net::TcpStream::connect(engine).await.unwrap();
        let (app_read, mut app_write) = app.into_split();
        let (mut server_read, mut server_write) = server.into_split();
        tokio::spawn(async move { tokio::io::copy(&mut server_read, &mut app_write).await });
        let mut lines = BufReader::new(app_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            seen.lock().unwrap().push(serde_json::from_str(&line).unwrap());
            server_write.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        }
    });
    (addr, frames)
}

/// An error whose `Display` panics.
struct Unprintable;

impl std::fmt::Display for Unprintable {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("display of the app")
    }
}

#[derive(Serialize, Deserialize)]
struct Payload(Trap);

#[tokio::test]
async fn a_job_survives_a_hostile_payload_result_and_error() {
    let (addr, frames) =
        fake(|f| record_ok(f).map(|_| json!({"t": "ok", "capture_response": true}))).await;
    child("child_hostile_jobs", &addr, &[("REPROIT_MODE", "record")]).await;
    let skips = frames_of(&frames, "skip", 2).await;
    assert!(skips.iter().all(|s| s["reason"] == "unreadable"), "{skips:?}");
    let ends = frames_of(&frames, "end", 4).await;
    let messages: Vec<_> = ends.iter().map(|e| &e["outcome"]["error"]["message"]).collect();
    assert!(messages.contains(&&json!("the Display of the error panicked")), "{ends:?}");
    assert!(ends.iter().all(|e| e["outcome"].get("response").is_none()), "{ends:?}");
}

#[tokio::test]
async fn child_hostile_jobs() {
    if !in_child() {
        return;
    }
    let deep = reproit::run_op("deep", Deep(100_000), |d| async move { Ok::<_, String>(d.0) });
    assert_eq!(deep.await, Ok(100_000));
    let trap = Payload(Trap("panic".to_owned()));
    let kept = reproit::run_op("trap", trap, |p| async move { Ok::<_, String>(p.0.0) });
    assert_eq!(kept.await.as_deref(), Ok("panic"));
    let job = reproit::job("result", |n: u8, _| async move {
        Ok::<_, String>(Trap(if n == 0 { "panic" } else { "error" }.to_owned()))
    });
    assert_eq!(job.run(0, []).await.map(|t| t.0).as_deref(), Ok("panic"));
    let deep = reproit::job("deep-result", |n: usize, _| async move { Ok::<_, String>(Deep(n)) });
    assert_eq!(deep.run(100_000, []).await.map(|d| d.0), Ok(100_000));
    let unprintable = reproit::run_op("error", 1, |_| async { Err::<(), _>(Unprintable) });
    assert!(unprintable.await.is_err());
}
