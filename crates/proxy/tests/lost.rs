//! A codec that cannot follow a connection relays it, warns once without any payload byte, and
//! tells the hub that the ops in flight can miss calls.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::{FakeHub, pg_startup_message, start};
use reproit_proxy::{Mode, MongoProxy, PostgresProxy, encode_msg};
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
