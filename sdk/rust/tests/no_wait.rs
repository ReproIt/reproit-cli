//! Handlers that do not wait for the reply to their `start`, against the fake control server.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
use common::{Frames, fake, frames_of, record_ok};
use reproit::{Mode, ReproitLayer};
use serde_json::{Value, json};
use tower::ServiceExt as _;

/// Far under the record budget of 2 s.
const AT_ONCE: Duration = Duration::from_millis(500);
/// A handler that waits for a silent engine takes the record budget.
const WAITED: Duration = Duration::from_millis(1500);
/// Past the lease of 1 s.
const STALE: Duration = Duration::from_millis(1100);

/// Answers `start`s and `skip`s in turn with `replies`, then no more. Each `end` gets `ok`.
async fn engine(replies: Vec<Value>) -> (String, Frames) {
    let next = AtomicUsize::new(0);
    fake(move |f| {
        if f["t"] == "end" {
            return record_ok(f);
        }
        replies.get(next.fetch_add(1, SeqCst)).cloned()
    })
    .await
}

fn allow() -> Value {
    json!({"t": "ok", "no_wait": true})
}

fn app(addr: &str, mode: Mode) -> Router {
    Router::new()
        .route("/", post(|body: String| async move { body.len().to_string() }))
        .layer(ReproitLayer::new(addr, mode))
}

/// Returns how long the request took.
async fn ask(router: &Router, body: impl Into<Body>) -> Duration {
    let began = Instant::now();
    let request = Request::post("/").body(body.into()).unwrap();
    let resp = router.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), 200);
    began.elapsed()
}

#[tokio::test]
async fn an_allowed_handler_runs_before_the_reply_and_a_skip_still_waits() {
    let (addr, frames) = engine(vec![allow()]).await;
    let router = app(&addr, Mode::Record);
    ask(&router, "a").await;
    let took = ask(&router, "b").await;
    assert!(took < AT_ONCE, "{took:?}");
    let ends = frames_of(&frames, "end", 2).await;
    let all = frames.lock().unwrap().clone();
    let kinds: Vec<_> = all.iter().map(|f| f["t"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["hello", "start", "end", "start", "end"]);
    assert_eq!(all[1].get("no_wait"), None, "the first `start` of a connection");
    assert_eq!((&all[3]["no_wait"], &all[3]["op"]), (&json!(true), &ends[1]["op"]));
    // Each zero byte takes six in JSON, so this `start` does not fit in a frame.
    let took = ask(&router, vec![0; 2 << 20]).await;
    assert!(took >= WAITED, "{took:?}");
    assert_eq!(frames_of(&frames, "skip", 1).await[0].get("no_wait"), None);
}

#[tokio::test]
async fn a_reply_without_the_permission_makes_the_next_handler_wait() {
    let (addr, frames) = engine(vec![allow(), json!({"t": "ok"})]).await;
    let router = app(&addr, Mode::Record);
    ask(&router, "a").await;
    ask(&router, "b").await;
    // The reply to the unwaited `start` arrives in the background.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let took = ask(&router, "c").await;
    assert!(took >= WAITED, "{took:?}");
    assert_eq!(frames_of(&frames, "start", 3).await[2]["no_wait"], false);
}

#[tokio::test]
async fn a_silent_engine_makes_a_handler_wait_after_the_lease() {
    let (addr, frames) = engine(vec![allow()]).await;
    let router = app(&addr, Mode::Record);
    ask(&router, "a").await;
    tokio::time::sleep(STALE).await;
    let took = ask(&router, "b").await;
    assert!(took >= WAITED, "{took:?}");
    assert!(ask(&router, "c").await < AT_ONCE, "the breaker is open");
    let starts = frames_of(&frames, "start", 2).await;
    assert_eq!((starts.len(), &starts[1]["no_wait"]), (2, &json!(true)));
}

#[tokio::test]
async fn a_late_reply_to_an_unwaited_start_trips_the_breaker() {
    let (addr, frames) = engine(vec![allow()]).await;
    let router = app(&addr, Mode::Record);
    ask(&router, "a").await;
    assert!(ask(&router, "b").await < AT_ONCE);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(ask(&router, "c").await < AT_ONCE, "the breaker is open");
    frames_of(&frames, "end", 2).await;
    assert_eq!(frames_of(&frames, "start", 2).await.len(), 2);
}

#[tokio::test]
async fn replay_waits_and_never_sends_the_field() {
    let ticks = json!({"t": "ticks", "ticks": {}, "no_wait": true});
    let (addr, frames) = engine(vec![ticks.clone(), ticks]).await;
    let router = app(&addr, Mode::Replay);
    for op in ["op-1", "op-2"] {
        let request = Request::post("/").header("x-reproit-op", op).body(Body::empty()).unwrap();
        assert_eq!(router.clone().oneshot(request).await.unwrap().status(), 200);
    }
    let starts = frames_of(&frames, "start", 2).await;
    assert!(starts.iter().all(|s| s.get("no_wait").is_none()), "{starts:?}");
}
