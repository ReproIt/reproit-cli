//! Response capture: the shim copies the app's response into `end` only when the engine asks.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::routing::get;
use reproit::{Mode, ReproitLayer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// A fake engine. It answers `start` with `start_reply` and returns the `end` frames it saw.
async fn engine(start_reply: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let ends = Arc::new(Mutex::new(Vec::new()));
    let seen = ends.clone();
    tokio::spawn(async move {
        let (rd, mut wr) = listener.accept().await.unwrap().0.into_split();
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let mut out = match frame["t"].as_str() {
                Some("start") => start_reply.clone(),
                Some("end") => {
                    seen.lock().unwrap().push(frame.clone());
                    json!({"t": "ok"})
                }
                _ => json!({"t": "hello"}),
            };
            out["id"] = frame["id"].clone();
            wr.write_all(format!("{out}\n").as_bytes()).await.unwrap();
        }
    });
    (addr, ends)
}

/// Runs one request and returns the response outcome of its `end` frame and the body the client got.
async fn run(mode: Mode, start_reply: Value, size: usize) -> (Value, usize) {
    let (addr, ends) = engine(start_reply).await;
    let app = Router::new()
        .route(
            "/r",
            get(move || async move {
                let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(size));
                ([("content-type", "application/json"), ("x-app", "1")], body)
            }),
        )
        .layer(ReproitLayer::new(addr, mode));
    let req = Request::get("/r").header("x-reproit-op", "op1").body(Body::empty()).unwrap();
    let body = app.oneshot(req).await.unwrap().into_body();
    let got = to_bytes(body, 8 << 20).await.unwrap().len();
    for _ in 0..200 {
        if let Some(end) = ends.lock().unwrap().first() {
            return (end["outcome"].clone(), got);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no end frame");
}

fn ok(flag: Option<bool>) -> Value {
    flag.map_or(json!({"t": "ok"}), |f| json!({"t": "ok", "capture_response": f}))
}

#[tokio::test]
async fn response_is_captured_when_the_engine_asks() {
    let (outcome, _) = run(Mode::Record, ok(Some(true)), 3).await;
    let expect = json!({"status": 200, "headers": [["content-type", "application/json"],
        ["x-app", "1"]], "body": {"text": "{\"pad\":\"xxx\"}"}});
    assert_eq!(outcome["response"], expect);
}

#[tokio::test]
async fn response_is_left_out_without_the_flag() {
    for reply in [ok(None), ok(Some(false))] {
        let (outcome, _) = run(Mode::Record, reply, 3).await;
        assert!(outcome.get("response").is_none(), "{outcome}");
    }
}

#[tokio::test]
async fn response_over_the_cap_is_left_out_and_still_served() {
    let (outcome, got) = run(Mode::Record, ok(Some(true)), 4 << 20).await;
    assert!(outcome.get("response").is_none());
    assert_eq!(got, (4 << 20) + 10, "the client gets the whole body");
}

#[tokio::test]
async fn replay_always_captures_the_response() {
    let (outcome, _) = run(Mode::Replay, json!({"t": "ticks", "ticks": {}}), 3).await;
    assert_eq!(outcome["response"]["body"], json!({"text": "{\"pad\":\"xxx\"}"}));
}
