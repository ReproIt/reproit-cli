//! HTTP/2 record mode when a side misbehaves or takes long: GOAWAY and refused streams, a quiet
//! side of a two-way stream, a long or stalled upload, and a cancelled call. Every test sets the
//! same short timeouts, which are process wide, so these tests have their own binary.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use common::{FakeHub, http_proxy, start};
use h2::client::{ResponseFuture, SendRequest};
use h2::server::SendResponse;
use h2::{Ping, Reason, RecvStream, SendStream};
use http::{Request, Response};
use reproit_proxy::{HttpMode, set_idle_timeout_ms, set_upstream_timeout_ms};
use reproit_record::{Call, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep, timeout};

const IDLE: Duration = Duration::from_millis(1500);
/// Far over what a passing test takes, so that only a hang reaches it.
const HANG: Duration = Duration::from_secs(20);

/// An h2c upstream. `serve` gets each connection with its number.
async fn upstream<F: Future<Output = ()> + Send + 'static>(
    serve: impl Fn(TcpStream, usize) -> F + Send + 'static,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (addr, count) = (listener.local_addr().unwrap(), Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&count);
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(serve(tcp, seen.fetch_add(1, Ordering::SeqCst)));
        }
    });
    (addr, count)
}

/// Serves a connection with one task per stream.
async fn streams<F: Future<Output = ()> + Send + 'static>(
    tcp: TcpStream,
    handle: impl Fn(Request<RecvStream>, SendResponse<Bytes>) -> F,
) {
    let mut conn = h2::server::handshake(tcp).await.unwrap();
    while let Some(Ok((req, respond))) = conn.accept().await {
        tokio::spawn(handle(req, respond));
    }
}

/// A record proxy and an app connection to it.
async fn connect() -> (SendRequest<Bytes>, Arc<FakeHub>) {
    set_idle_timeout_ms(u64::try_from(IDLE.as_millis()).unwrap());
    set_upstream_timeout_ms(500);
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (send, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move { drop(conn.await) });
    (send, hub)
}

/// Starts a `POST` tagged with op `op7`, with its request body still open.
async fn post(
    send: &SendRequest<Bytes>,
    uri: String,
    grpc: bool,
) -> (ResponseFuture, SendStream<Bytes>) {
    let kind = if grpc { "application/grpc" } else { "text/plain" };
    let req = Request::post(uri).header("content-type", kind).header("x-reproit-op", "op7");
    let mut send = send.clone().ready().await.unwrap();
    send.send_request(req.body(()).unwrap(), false).unwrap()
}

fn put(tx: &mut SendStream<Bytes>, data: &'static str, end: bool) {
    tx.send_data(Bytes::from_static(data.as_bytes()), end).unwrap();
}

/// The next DATA of a stream, `None` at its end or reset.
async fn chunk(rx: &mut RecvStream) -> Option<Result<Bytes, h2::Error>> {
    let next = timeout(HANG, rx.data()).await.expect("the stream hangs");
    if let Some(Ok(data)) = &next {
        rx.flow_control().release_capacity(data.len()).unwrap();
    }
    next
}

async fn body(rx: &mut RecvStream) -> Result<String, h2::Error> {
    let mut all = Vec::new();
    while let Some(next) = chunk(rx).await {
        all.extend_from_slice(&next?);
    }
    Ok(String::from_utf8(all).unwrap())
}

async fn answer(response: ResponseFuture) -> Result<(u16, String), h2::Error> {
    let (parts, mut rx) = timeout(HANG, response).await.expect("no response")?.into_parts();
    Ok((parts.status.as_u16(), body(&mut rx).await?))
}

fn reply(respond: &mut SendResponse<Bytes>, text: String) {
    let mut tx = respond.send_response(Response::new(()), false).unwrap();
    tx.send_data(text.into(), true).unwrap();
}

/// Answers with the request body.
async fn echo(req: Request<RecvStream>, mut respond: SendResponse<Bytes>) {
    let Ok(text) = body(&mut req.into_body()).await else { return };
    reply(&mut respond, text);
}

/// The recorded request body and response status of each call.
fn recorded(hub: &FakeHub) -> Vec<(Vec<u8>, u16)> {
    let effects = hub.effects();
    let pair = |(_, effect, _): &(_, reproit_record::Effect, _)| {
        let (Call::Http { body, .. }, Reply::Http { status, .. }) = (&effect.call, &effect.reply)
        else {
            panic!("{effect:?}")
        };
        (body.to_bytes().unwrap(), *status)
    };
    effects.iter().map(pair).collect()
}

/// A connection that got GOAWAY takes no new stream, also while a stream is open on it. Else
/// each new call gets 502, which is recorded as the server's reply.
#[tokio::test]
async fn after_goaway_new_streams_use_a_new_connection_and_old_ones_finish() {
    let (gone, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let notes = (Arc::clone(&gone), Arc::clone(&release));
    let (up, connections) = upstream(move |tcp, n| {
        let (gone, release) = notes.clone();
        async move {
            if n > 0 {
                return streams(tcp, echo).await;
            }
            let mut conn = h2::server::handshake(tcp).await.unwrap();
            let (_req, mut held) = conn.accept().await.unwrap().unwrap();
            conn.graceful_shutdown();
            let mut ping = conn.ping_pong().unwrap();
            tokio::spawn(async move {
                // The pong shows that the proxy has read the GOAWAY before the ping.
                ping.ping(Ping::opaque()).await.unwrap();
                gone.notify_one();
                release.notified().await;
                reply(&mut held, "old".into());
            });
            while conn.accept().await.is_some() {}
        }
    })
    .await;
    let (send, hub) = connect().await;
    let (first, mut tx) = post(&send, format!("http://{up}/first"), false).await;
    put(&mut tx, "a", true);
    timeout(HANG, gone.notified()).await.unwrap();
    let (second, mut tx) = post(&send, format!("http://{up}/second"), false).await;
    put(&mut tx, "b", true);
    assert_eq!(answer(second).await.unwrap(), (200, "b".into()));
    release.notify_one();
    assert_eq!(answer(first).await.unwrap(), (200, "old".into()));
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), [(b"b".to_vec(), 200), (b"a".to_vec(), 200)]);
    assert_eq!(connections.load(Ordering::SeqCst), 2);
}

/// A stream above the last stream ID of a GOAWAY was not processed, so it is sent again.
#[tokio::test]
async fn a_stream_that_goaway_leaves_out_is_sent_again() {
    let (up, connections) = upstream(|mut tcp, n| async move {
        if n > 0 {
            return streams(tcp, echo).await;
        }
        // An empty SETTINGS frame, then the client's preface and frames up to HEADERS.
        tcp.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();
        tcp.read_exact(&mut [0; 24]).await.unwrap();
        let mut head = [0; 9];
        while head[3] != 1 {
            tcp.read_exact(&mut head).await.unwrap();
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
            tcp.read_exact(&mut vec![0; len as usize]).await.unwrap();
        }
        // GOAWAY with last stream ID 0 and NO_ERROR.
        let goaway = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        tcp.write_all(&goaway).await.unwrap();
        let _ = tcp.read_to_end(&mut Vec::new()).await;
    })
    .await;
    let (send, hub) = connect().await;
    let (response, mut tx) = post(&send, format!("http://{up}/"), false).await;
    put(&mut tx, "once", true);
    assert_eq!(answer(response).await.unwrap(), (200, "once".into()));
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), [(b"once".to_vec(), 200)]);
    assert_eq!(connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_refused_stream_is_sent_once_more_and_other_resets_are_not() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (refused, mut refusals) = mpsc::unbounded_channel();
    let count = Arc::clone(&attempts);
    let (up, _) = upstream(move |tcp, _| {
        let (count, refused) = (Arc::clone(&count), refused.clone());
        streams(tcp, move |req, mut respond| {
            let (attempt, refused) = (count.fetch_add(1, Ordering::SeqCst), refused.clone());
            async move {
                let path = req.uri().path().to_owned();
                if path == "/broken" {
                    return respond.send_reset(Reason::INTERNAL_ERROR);
                }
                if path == "/always" || attempt == 0 {
                    respond.send_reset(Reason::REFUSED_STREAM);
                    return refused.send(()).unwrap();
                }
                echo(req, respond).await;
            }
        })
    })
    .await;
    let (send, hub) = connect().await;
    let (response, mut tx) = post(&send, format!("http://{up}/first"), false).await;
    put(&mut tx, "half ", false);
    refusals.recv().await.unwrap();
    put(&mut tx, "and half", true);
    assert_eq!(answer(response).await.unwrap(), (200, "half and half".into()));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    for (path, reason, sends) in
        [("always", Reason::REFUSED_STREAM, 2), ("broken", Reason::INTERNAL_ERROR, 1)]
    {
        let before = attempts.load(Ordering::SeqCst);
        let (response, mut tx) = post(&send, format!("http://{up}/{path}"), false).await;
        put(&mut tx, "x", true);
        assert_eq!(answer(response).await.unwrap_err().reason(), Some(reason), "{path}");
        assert_eq!(attempts.load(Ordering::SeqCst) - before, sends, "{path}");
    }
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), [(b"half and half".to_vec(), 200)]);
}

/// Both directions share one idle time, so a two-way stream stays open while only the server
/// sends.
#[tokio::test]
async fn a_quiet_client_keeps_a_stream_until_both_sides_are_idle() {
    let (up, _) = upstream(|tcp, _| {
        streams(tcp, |req, mut respond| async move {
            let _open = req;
            let mut tx = respond.send_response(Response::new(()), false).unwrap();
            for _ in 0..16 {
                sleep(IDLE / 10).await;
                put(&mut tx, "m", false);
            }
            std::future::poll_fn(|cx| tx.poll_reset(cx)).await.unwrap();
        })
    })
    .await;
    let (send, hub) = connect().await;
    let (response, _tx) = post(&send, format!("http://{up}/"), true).await;
    let mut rx = timeout(HANG, response).await.unwrap().unwrap().into_body();
    for i in 0..16 {
        assert_eq!(chunk(&mut rx).await.expect("open").unwrap(), "m", "message {i}");
    }
    assert!(chunk(&mut rx).await.expect("reset").is_err(), "idle both ways ends the stream");
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), []);
}

/// The response timer does not run during the upload, so a long upload gets no false 504.
#[tokio::test]
async fn the_response_timer_starts_when_the_upload_ends() {
    let (up, _) = upstream(|tcp, _| streams(tcp, echo)).await;
    let (send, hub) = connect().await;
    let (response, mut tx) = post(&send, format!("http://{up}/"), false).await;
    for _ in 0..8 {
        put(&mut tx, "u", false);
        sleep(Duration::from_millis(150)).await;
    }
    put(&mut tx, "", true);
    assert_eq!(answer(response).await.unwrap(), (200, "uuuuuuuu".into()));
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), [(b"uuuuuuuu".to_vec(), 200)]);
}

#[tokio::test]
async fn a_stalled_upload_is_reset_after_the_idle_time() {
    let (up, _) = upstream(|tcp, _| streams(tcp, echo)).await;
    let (send, hub) = connect().await;
    let (response, mut tx) = post(&send, format!("http://{up}/"), false).await;
    put(&mut tx, "u", false);
    assert!(answer(response).await.unwrap_err().is_reset());
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), []);
}

#[tokio::test]
async fn a_server_can_answer_before_the_upload_ends() {
    let (got, mut bodies) = mpsc::unbounded_channel();
    let (up, _) = upstream(move |tcp, _| {
        let got = got.clone();
        streams(tcp, move |req, mut respond| {
            let got = got.clone();
            async move {
                reply(&mut respond, "early".into());
                got.send(body(&mut req.into_body()).await.unwrap()).unwrap();
            }
        })
    })
    .await;
    let (send, hub) = connect().await;
    let (response, mut tx) = post(&send, format!("http://{up}/"), false).await;
    put(&mut tx, "be", false);
    assert_eq!(answer(response).await.unwrap(), (200, "early".into()));
    put(&mut tx, "fore", true);
    assert_eq!(timeout(HANG, bodies.recv()).await.unwrap().unwrap(), "before");
    assert_eq!(hub.settled_open_calls().await, 0);
}

/// A reset by the app reaches the server at once, not at a timeout. The call is not recorded:
/// the app got no whole reply.
#[tokio::test]
async fn a_cancelled_call_is_reset_upstream_and_not_recorded() {
    let (event, mut events) = mpsc::unbounded_channel();
    let (up, _) = upstream(move |tcp, _| {
        let event = event.clone();
        streams(tcp, move |req, mut respond| {
            let event = event.clone();
            async move {
                let mid = req.uri().path() == "/mid";
                let mut request = req.into_body();
                body(&mut request).await.unwrap();
                let reason = if mid {
                    let mut tx = respond.send_response(Response::new(()), false).unwrap();
                    put(&mut tx, "part", false);
                    std::future::poll_fn(|cx| tx.poll_reset(cx)).await
                } else {
                    event.send(None).unwrap();
                    std::future::poll_fn(|cx| respond.poll_reset(cx)).await
                };
                event.send(Some(reason.unwrap())).unwrap();
            }
        })
    })
    .await;
    let (send, hub) = connect().await;
    for path in ["head", "mid"] {
        let (response, mut tx) = post(&send, format!("http://{up}/{path}"), true).await;
        put(&mut tx, "q", true);
        // The unread handle of the response stays alive, so only the reset below ends the call.
        let _handle = if path == "mid" {
            let mut rx = timeout(HANG, response).await.unwrap().unwrap().into_body();
            assert_eq!(chunk(&mut rx).await.unwrap().unwrap(), "part");
            (Some(rx), None)
        } else {
            assert_eq!(timeout(HANG, events.recv()).await.unwrap(), Some(None));
            (None, Some(response))
        };
        tx.send_reset(Reason::CANCEL);
        // Sooner than any timeout of the proxy, so only the reset itself can pass it on.
        let reset = timeout(IDLE * 2 / 3, events.recv()).await;
        assert_eq!(reset.expect(path), Some(Some(Reason::CANCEL)), "{path}");
    }
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(recorded(&hub), []);
    assert_eq!(*hub.lost_calls.lock().unwrap(), [], "the app gave the calls up itself");
}

/// The app sees a reset that replay cannot give it, so the op misses a call.
#[tokio::test]
async fn a_stream_that_the_upstream_cuts_is_a_lost_call() {
    let (up, _) = upstream(|tcp, n| async move {
        if n > 0 {
            // The connection ends in the middle of a body.
            let mut conn = h2::server::handshake(tcp).await.unwrap();
            let (_req, mut respond) = conn.accept().await.unwrap().unwrap();
            let mut tx = respond.send_response(Response::new(()), false).unwrap();
            put(&mut tx, "part", false);
            let _ = timeout(Duration::from_millis(200), conn.accept()).await;
            return;
        }
        streams(tcp, |req, mut respond| async move {
            if req.uri().path() == "/head" {
                return respond.send_reset(Reason::INTERNAL_ERROR);
            }
            let mut tx = respond.send_response(Response::new(()), false).unwrap();
            put(&mut tx, "part", false);
            sleep(Duration::from_millis(50)).await;
            tx.send_reset(Reason::INTERNAL_ERROR);
        })
        .await;
    })
    .await;
    let (send, hub) = connect().await;
    let (other, other_hub) = connect().await;
    for (send, hub, path) in
        [(&send, &hub, "head"), (&send, &hub, "mid"), (&other, &other_hub, "closed")]
    {
        let before = hub.lost_calls.lock().unwrap().len();
        let (response, mut tx) = post(send, format!("http://{up}/{path}"), true).await;
        put(&mut tx, "q", true);
        assert!(answer(response).await.is_err(), "{path}");
        assert_eq!(hub.settled_open_calls().await, 0, "{path}");
        assert_eq!(hub.lost_calls.lock().unwrap().len(), before + 1, "{path}");
        assert_eq!(recorded(hub), [], "{path}");
    }
}
