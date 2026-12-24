//! A codec that cannot follow a connection relays it, warns once without any payload byte, and
//! tells the hub that the ops in flight can miss calls. An HTTP call that the proxy passes on
//! and cannot record is lost for its own op only.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::{FakeHub, http_proxy, pg_startup_message, start};
use reproit_proxy::{
    Attribution, HttpMode, MAX_FRAME_BYTES, Mode, MongoProxy, PostgresProxy, encode_msg,
};
use reproit_record::OpId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// An `OP_COMPRESSED` message (opcode 2012), which the proxy does not decode.
fn compressed() -> Vec<u8> {
    let payload = b"fake-secret-payload";
    let len = i32::try_from(16 + payload.len()).unwrap();
    let head = [len, 1, 0, 2012].map(i32::to_le_bytes).concat();
    [head, payload.to_vec()].concat()
}

/// An upstream that answers `ok` to each read.
async fn upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                while tcp.read(&mut [0; 1024]).await.is_ok_and(|n| n > 0) {
                    tcp.write_all(b"ok").await.unwrap();
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn compressed_mongo_marks_ops_lost() {
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: upstream().await, tls: None };
    let (addr, stats) = start(MongoProxy { mode }, &hub).await;
    // Two connections, so that the second warning falls under the rate limit.
    let mut clients = Vec::new();
    for _ in 0..2 {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&compressed()).await.unwrap();
        client.read_exact(&mut [0; 2]).await.unwrap();
        let at_stop = hub.lost.load(Ordering::SeqCst);
        assert!(at_stop > 0, "the ops in flight are marked at once");
        client.write_all(b"more").await.unwrap();
        client.read_exact(&mut [0; 2]).await.unwrap();
        assert!(hub.lost.load(Ordering::SeqCst) > at_stop, "so are those of a later call");
        clients.push(client);
    }
    assert_eq!(stats.snapshot().fail_open, 2);
}

/// Runs the test above in a child process, because the warning goes to stderr.
#[test]
fn the_warning_names_the_protocol_and_reason_and_no_payload() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "compressed_mongo_marks_ops_lost", "--nocapture"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let warnings: Vec<_> = stderr.lines().filter(|l| l.starts_with("reproit: ")).collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("Mongo: stopped recording"), "{stderr}");
    assert!(warnings[0].contains("OP_COMPRESSED"), "{stderr}");
    assert!(!stderr.contains("fake-secret"), "{stderr}");
}

/// An app that drops a request while its pool still logs in resets that socket. The connection
/// never carried a call, so the other ops in flight miss nothing.
#[tokio::test]
async fn a_reset_during_the_postgres_login_loses_no_op() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(&pg_startup_message()).await.unwrap();
    let (mut server, _) = listener.accept().await.unwrap();
    server.write_all(&encode_msg(b'R', &3u32.to_be_bytes())).await.unwrap(); // Asks for a password.
    client.read_exact(&mut [0; 9]).await.unwrap();
    client.set_zero_linger().unwrap();
    drop(client);
    // The proxy closes its side once it is done with the connection.
    while server.read(&mut [0; 1024]).await.is_ok_and(|n| n > 0) {}
    assert_eq!((hub.lost.load(Ordering::SeqCst), stats.snapshot().fail_open), (0, 0));
}

/// Sends one request of op `a` through the HTTP proxy to an upstream that answers `reply` and
/// closes. The proxy must end the call as lost, and record nothing.
async fn assert_http_call_is_lost(headers: &str, reply: Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        assert!(tcp.read(&mut [0; 1024]).await.unwrap() > 0);
        tcp.write_all(&reply).await.unwrap();
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let request =
        format!("GET http://{upstream}/x HTTP/1.1\r\nHost: x\r\nx-reproit-op: a\r\n{headers}\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
    client.shutdown().await.unwrap();
    // A reset after the reply is an end of the connection too.
    let _ = client.read_to_end(&mut Vec::new()).await;
    assert_eq!(hub.settled_open_calls().await, 0, "the call stayed open");
    let op = Attribution::Op(OpId::try_from("a".to_owned()).unwrap());
    assert_eq!(*hub.lost_calls.lock().unwrap(), [op]);
    assert_eq!(hub.effects(), []);
}

#[tokio::test]
async fn an_unfollowable_http_response_is_a_lost_call() {
    assert_http_call_is_lost("", b"HTTP/1.1 999 Odd\r\n\r\nraw".to_vec()).await;
}

#[tokio::test]
async fn an_http_body_cut_short_is_a_lost_call() {
    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc".to_vec();
    assert_http_call_is_lost("", reply).await;
}

#[tokio::test]
async fn an_http_body_over_the_limit_is_a_lost_call() {
    let size = MAX_FRAME_BYTES + 1;
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {size}\r\n\r\n");
    assert_http_call_is_lost("", [head.into_bytes(), vec![b'x'; size]].concat()).await;
}

#[tokio::test]
async fn a_raw_relayed_http_request_is_a_lost_call() {
    let reply = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n".to_vec();
    assert_http_call_is_lost("Upgrade: websocket\r\n", reply).await;
}

/// The app sees its connection end, and replay has no reply that does the same.
#[tokio::test]
async fn an_http_call_that_the_upstream_resets_is_a_lost_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        // A close with unread bytes sends a reset.
        tcp.peek(&mut [0; 1]).await.unwrap();
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let head = format!("GET http://{upstream}/x HTTP/1.1\r\nhost: a\r\nx-reproit-op: a\r\n\r\n");
    client.write_all(head.as_bytes()).await.unwrap();
    let _ = client.read_to_end(&mut Vec::new()).await;
    let op = Attribution::Op(OpId::try_from("a".to_owned()).unwrap());
    assert_eq!(*hub.lost_calls.lock().unwrap(), [op]);
}
