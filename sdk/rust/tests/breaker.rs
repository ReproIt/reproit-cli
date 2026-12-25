//! An engine that accepts frames and never answers costs one budget, not one for each request.

mod child;
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
use child::{child, in_child};
use common::{Frames, fake, frames_of, record_ok};
use reproit::{Mode, ReproitLayer};
use serde_json::json;
use tokio::net::TcpSocket;
use tower::ServiceExt as _;

/// The record budget is 2 s. Slack for a busy machine stays far under a second budget.
const ONE_BUDGET: Duration = Duration::from_millis(3500);
const NO_WAIT: Duration = Duration::from_millis(500);

/// Says hello, and answers the other frames only while `answers` is set.
async fn moody(answers: &Arc<AtomicBool>) -> (String, Frames) {
    let answers = answers.clone();
    fake(move |f| record_ok(f).filter(|_| answers.load(SeqCst))).await
}

fn app(addr: &str, mode: Mode) -> Router {
    Router::new()
        .route("/", post(|body: String| async move { body }))
        .layer(ReproitLayer::new(addr, mode))
}

/// One request that the handler must answer. Returns how long it took.
async fn ask(router: Router) -> Duration {
    let began = Instant::now();
    let resp = router.oneshot(Request::post("/").body(Body::from("hi")).unwrap()).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(axum::body::to_bytes(resp.into_body(), 99).await.unwrap(), "hi");
    began.elapsed()
}

/// Moves the clock of the layer past the cooldown of 30 s.
async fn cool_down() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
}

fn count(frames: &Frames, kind: &str) -> usize {
    frames.lock().unwrap().iter().filter(|f| f["t"] == kind).count()
}

#[tokio::test]
async fn a_hung_engine_costs_one_budget_and_recording_resumes() {
    let answers = Arc::new(AtomicBool::new(false));
    let (addr, frames) = moody(&answers).await;
    let router = app(&addr, Mode::Record);

    let first = ask(router.clone()).await;
    assert!(first < ONE_BUDGET, "{first:?}");
    for _ in 0..5 {
        let next = ask(router.clone()).await;
        assert!(next < NO_WAIT, "an open breaker still waits: {next:?}");
    }
    assert_eq!(count(&frames, "start"), 1);

    // After the cooldown one request probes, and the requests beside it do not wait.
    cool_down().await;
    let mut took: Vec<_> = futures::future::join_all((0..6).map(|_| ask(router.clone()))).await;
    took.sort();
    assert!(took[4] < NO_WAIT && took[5] < ONE_BUDGET, "{took:?}");
    assert_eq!(count(&frames, "start"), 2, "one probe");
    assert!(ask(router.clone()).await < NO_WAIT, "a failed probe starts a new cooldown");

    answers.store(true, SeqCst);
    cool_down().await;
    assert!(ask(router.clone()).await < NO_WAIT);
    assert!(ask(router).await < NO_WAIT);
    let (starts, ends) = (frames_of(&frames, "start", 4).await, frames_of(&frames, "end", 4).await);
    assert_eq!((starts.len(), ends.len()), (4, 4), "each start has an end, also a late one");
    for (n, (start, end)) in starts.iter().zip(&ends).enumerate() {
        let status = if n < 2 { 499 } else { 200 };
        assert_eq!((&end["op"], &end["outcome"]["status"]), (&start["op"], &json!(status)));
    }
    assert_eq!(count(&frames, "hello"), 1, "the connection stays open");
}

/// The engine answers `start` and then hangs. The op must still send its `end`.
#[tokio::test]
async fn an_op_that_started_ends_while_the_breaker_is_open() {
    let (addr, frames) =
        fake(|f| record_ok(f).filter(|_| f["req"]["body"]["text"] == "slow")).await;
    let slow = |body: String| async move {
        let wait = if body == "slow" { 2600 } else { 0 };
        tokio::time::sleep(Duration::from_millis(wait)).await;
        body
    };
    let router = Router::new().route("/", post(slow)).layer(ReproitLayer::new(&addr, Mode::Record));
    let request = Request::post("/").body(Body::from("slow")).unwrap();
    let open = tokio::spawn(router.clone().oneshot(request));
    frames_of(&frames, "start", 1).await;
    ask(router).await;
    assert_eq!(open.await.unwrap().unwrap().status(), 200);
    let ends = frames_of(&frames, "end", 2).await;
    let start = &frames_of(&frames, "start", 2).await[0];
    let end = ends.iter().find(|e| e["op"] == start["op"]).unwrap();
    assert_eq!(end["outcome"]["status"], 200);
}

/// An engine that does not read: the large frame never fits in the socket.
#[tokio::test]
async fn a_stalled_write_costs_one_budget() {
    let engine = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = engine.local_addr().unwrap().to_string();
    let router = Router::new()
        .route("/", post(|body: Body| async move { body }))
        .layer(ReproitLayer::new(&addr, Mode::Record));
    let mut took = Vec::new();
    for _ in 0..4 {
        let began = Instant::now();
        let body = Body::from(vec![b'x'; 4 << 20]);
        let resp = router.clone().oneshot(Request::post("/").body(body).unwrap()).await.unwrap();
        assert_eq!(resp.status(), 200);
        took.push(began.elapsed());
    }
    assert!(took[0] < ONE_BUDGET && took[1..].iter().all(|t| *t < NO_WAIT), "{took:?}");
}

/// A listener with a full queue: the connect itself hangs, as with a stopped engine.
#[tokio::test]
async fn a_hung_connect_does_not_queue_the_requests_behind_it() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    let _listener = socket.listen(1).unwrap();
    let mut held = Vec::new();
    loop {
        let connect = tokio::net::TcpStream::connect(addr);
        match tokio::time::timeout(Duration::from_millis(300), connect).await {
            Ok(Ok(stream)) => held.push(stream),
            // Windows refuses instead, which costs no wait.
            Ok(Err(_)) => return,
            Err(_) => break,
        }
        assert!(held.len() < 512, "the queue never fills");
    }
    let router = app(&addr.to_string(), Mode::Record);
    let took = futures::future::join_all((0..4).map(|_| ask(router.clone()))).await;
    assert!(took.iter().all(|t| *t < ONE_BUDGET), "each waits at most its own budget: {took:?}");
    let next = ask(router).await;
    assert!(next < NO_WAIT, "{next:?}");
}

/// A request that the app drops while it probes must not leave the breaker open for good.
#[tokio::test]
async fn a_dropped_probe_hands_over_to_the_next_request() {
    let answers = Arc::new(AtomicBool::new(false));
    let (addr, frames) = moody(&answers).await;
    let router = app(&addr, Mode::Record);
    ask(router.clone()).await;
    cool_down().await;
    let probe = tokio::time::timeout(Duration::from_millis(200), ask(router.clone())).await;
    assert!(probe.is_err(), "the probe waits for the engine");
    answers.store(true, SeqCst);
    ask(router).await;
    assert_eq!(frames_of(&frames, "start", 3).await.len(), 3);
}

#[tokio::test]
async fn jobs_use_the_breaker_too() {
    let (addr, frames) = moody(&Arc::new(AtomicBool::new(false))).await;
    child("child_jobs", &addr, &[("REPROIT_MODE", "record")]).await;
    assert_eq!((count(&frames, "start"), count(&frames, "hello")), (1, 1));
    let end = &frames_of(&frames, "end", 1).await[0]["outcome"];
    assert_eq!(*end, json!({"status": 499, "error": null}), "no failure of the job");
}

#[tokio::test]
async fn child_jobs() {
    if !in_child() {
        return;
    }
    let echo = |n: u32| async move { Ok::<_, String>(n) };
    let job = reproit::job("mail", move |n, _| echo(n));
    let mut took = Vec::new();
    for n in 0..4 {
        let began = Instant::now();
        assert_eq!(job.run(n, []).await, Ok(n));
        assert_eq!(reproit::run_op("plain", n, echo).await, Ok(n));
        took.push(began.elapsed());
    }
    assert!(took[0] < ONE_BUDGET && took[1..].iter().all(|t| *t < NO_WAIT), "{took:?}");
    // The `end` of the op that timed out goes out in the background.
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// Replay never runs live code for a slow engine: it waits far past the record budget.
#[tokio::test]
async fn replay_never_trips() {
    let (addr, frames) = moody(&Arc::new(AtomicBool::new(false))).await;
    let router = app(&addr, Mode::Replay);
    for n in 1..=3 {
        let request = Request::post("/").header("x-reproit-op", format!("op-{n}"));
        let request = request.body(Body::from("hi")).unwrap();
        let waits =
            tokio::time::timeout(Duration::from_millis(2300), router.clone().oneshot(request));
        assert!(waits.await.is_err(), "request {n} got an answer with no recorded data");
        assert_eq!(count(&frames, "start"), n);
    }
}
