//! A client that goes away before it has the whole response, on a real server. Record ends the op
//! with 499, which is no failure and no success. Replay sends no `end`.

mod common;

use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::routing::get;
use common::{fake, frames_of, record_ok};
use futures::stream::{self, StreamExt as _};
use reproit::{Mode, ReproitLayer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

fn endless() -> Body {
    let ticks = stream::repeat(()).then(|()| async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok::<_, Infallible>("tick")
    });
    Body::from_stream(ticks)
}

/// The outcomes of the op after a client asked for `path` and left. It waits for the head of the
/// response unless the handler hangs.
async fn outcomes(mode: Mode, path: &str) -> Vec<Value> {
    let (addr, frames) = fake(move |frame| match (mode, frame["t"].as_str()) {
        (Mode::Replay, Some("start")) => Some(json!({"t": "ticks", "ticks": {}})),
        (Mode::Record, Some("start")) => Some(json!({"t": "ok", "capture_response": true})),
        _ => record_ok(frame),
    })
    .await;
    let app = Router::new()
        .route("/hangs", get(std::future::pending::<()>))
        .route("/streams", get(|| async { endless() }))
        .route("/fails", get(|| async { (StatusCode::BAD_GATEWAY, endless()) }))
        .layer(ReproitLayer::new(addr, mode));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let request = format!("GET {path} HTTP/1.1\r\nhost: a\r\nx-reproit-op: op1\r\n\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
    frames_of(&frames, "start", 1).await;
    if path != "/hangs" {
        assert!(client.read(&mut [0; 1024]).await.unwrap() > 0);
    }
    drop(client);
    if mode == Mode::Record {
        frames_of(&frames, "end", 1).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen = frames.lock().unwrap();
    seen.iter().filter(|f| f["t"] == "end").map(|f| f["outcome"].clone()).collect()
}

#[tokio::test]
async fn a_client_that_leaves_early_is_never_a_success() {
    for (path, status) in [("/hangs", 499), ("/streams", 499), ("/fails", 502)] {
        let recorded = outcomes(Mode::Record, path).await;
        assert_eq!(recorded, [json!({"status": status, "error": null})], "{path}");
        assert_eq!(outcomes(Mode::Replay, path).await, Vec::<Value>::new(), "{path}");
    }
}
