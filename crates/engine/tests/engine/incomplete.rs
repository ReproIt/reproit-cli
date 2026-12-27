//! A capture that misses a call is dropped and counted, through the real proxies. A call whose
//! reply comes soon after the op ended is not missing.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Control, RecordStats, Recorder};
use reproit_proxy::{
    Attribution, HttpMode, HttpProxy, Hub, Mode, RedisProxy, Stats, WireProxy, serve,
};
use reproit_record::{Protocol, Ticks, TraceLink};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::{local_store, op, outcome, recorder, recorder_over, redis, request};

pub async fn start(proxy: impl WireProxy, recorder: &Arc<Recorder>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub: Arc<dyn Hub> = recorder.clone();
    tokio::spawn(serve(listener, Arc::new(proxy), hub, Arc::new(Stats::default())));
    addr
}

/// An upstream that answers each connection's first bytes with `reply` and then stays silent.
async fn silent_after(reply: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut open = Vec::new();
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            assert!(tcp.read(&mut [0; 1024]).await.unwrap() > 0);
            tcp.write_all(reply.as_bytes()).await.unwrap();
            open.push(tcp);
        }
    });
    addr
}

fn begin(recorder: &Recorder, id: &str) {
    recorder.start(op(id), request(), TraceLink::default());
}

async fn end(recorder: &Recorder, id: &str, status: u16) -> RecordStats {
    recorder.end(op(id), outcome(status), Ticks::default());
    recorder.flush().await;
    recorder.stats()
}

/// Waits until the proxy gave the call of the only op to the recorder.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn a_hung_redis_command_drops_the_capture() {
    let recorder = recorder();
    let mode = Mode::Record { upstream: silent_after("").await.to_string(), tls: None };
    let addr = start(RedisProxy { mode }, &recorder).await;
    begin(&recorder, "a");
    let mut app = TcpStream::connect(addr).await.unwrap();
    app.write_all(b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n").await.unwrap();
    settle().await;
    let stats = end(&recorder, "a", 500).await;
    assert_eq!((stats.captures, stats.dropped_incomplete), (0, 1), "the command still waits");

    // The app gives up and closes the connection before its request fails.
    begin(&recorder, "b");
    let mut app = TcpStream::connect(addr).await.unwrap();
    app.write_all(b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n").await.unwrap();
    settle().await;
    drop(app);
    settle().await;
    let stats = end(&recorder, "b", 500).await;
    assert_eq!((stats.captures, stats.dropped_incomplete), (0, 2), "the app gave up");
}

#[tokio::test]
async fn a_hung_http_call_or_an_abandoned_body_drops_the_capture() {
    let replies = ["", "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npart"];
    for reply in replies {
        let upstream = silent_after(reply).await;
        for gives_up in [false, true] {
            let recorder = recorder();
            let proxy = HttpProxy {
                mode: HttpMode::Record,
                ca: None,
                routes: Arc::new([]),
                upstream_tls: None,
            };
            let addr = start(proxy, &recorder).await;
            begin(&recorder, "a");
            let mut app = TcpStream::connect(addr).await.unwrap();
            let get = format!("GET http://{upstream}/ HTTP/1.1\r\nHost: x\r\n\r\n");
            app.write_all(get.as_bytes()).await.unwrap();
            settle().await;
            let app = (!gives_up).then_some(app);
            settle().await;
            let stats = end(&recorder, "a", 500).await;
            let got = (stats.captures, stats.dropped_incomplete);
            assert_eq!(got, (0, 1), "reply {reply:?}, the app gives up: {gives_up}");
            drop(app);
        }
    }
}

/// A failed request often leaves a call behind that ends soon, such as its own error report. The
/// capture waits for it, and the calls of the next request do not become ambiguous.
#[tokio::test]
async fn a_reply_soon_after_the_end_is_in_the_capture() {
    let store = local_store("ending");
    let recorder = recorder_over(&store);
    begin(&recorder, "a");
    // A call that is done before the end must not end the wait for the late one.
    let done = recorder.attribute(Protocol::Redis, Some(&op("a")));
    recorder.record(done, redis(&["GET", "done"], "v"), false);
    let late = recorder.attribute(Protocol::Redis, Some(&op("a")));
    recorder.end(op("a"), outcome(500), Ticks::default());
    begin(&recorder, "b");
    assert_eq!(recorder.attribute(Protocol::Redis, None), Attribution::Op(op("b")));
    settle().await;
    recorder.record(late, redis(&["GET", "k"], "v"), false);
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_incomplete, stats.dropped_ambiguous), (1, 0, 0));
    let saved = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!((saved.op_id, saved.effects.len()), (op("a"), 2));
}

#[tokio::test]
async fn a_success_with_an_open_call_counts_no_drop() {
    let recorder = recorder();
    begin(&recorder, "a");
    let _open = recorder.attribute(Protocol::Redis, Some(&op("a")));
    let stats = end(&recorder, "a", 200).await;
    assert_eq!((stats.captures, stats.dropped_incomplete), (0, 0));
}
