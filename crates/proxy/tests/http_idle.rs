//! An upstream that goes silent in the middle of an HTTP body. The app must see a transfer error,
//! never a short body that looks whole. The idle time is process wide, so this is its own binary.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, http_proxy, start};
use reproit_proxy::{Attribution, HttpMode, set_idle_timeout_ms};
use reproit_record::OpId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const UNTIL_CLOSE: &str = "HTTP/1.1 200 OK\r\n\r\npart";
const CHUNKED: &str = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n4\r\npart\r\n";

/// Sends one request in HTTP `version` to an upstream that answers `reply` and then goes silent
/// or closes. Returns what the app got and how its connection ended, with the calls of the hub.
async fn fetch(
    version: &str,
    reply: &'static str,
    silent: bool,
) -> (String, std::io::Result<usize>, Arc<FakeHub>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        assert!(tcp.read(&mut [0; 1024]).await.unwrap() > 0);
        tcp.write_all(reply.as_bytes()).await.unwrap();
        if silent {
            std::future::pending::<()>().await;
        }
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    let request =
        format!("GET http://{upstream}/ HTTP/{version}\r\nHost: x\r\nx-reproit-op: a\r\n\r\n");
    app.write_all(request.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let read = app.read_buf(&mut got).await;
            // The last chunk ends the response, and the connection stays open.
            if !matches!(read, Ok(1..)) || got.ends_with(b"0\r\n\r\n") {
                return read;
            }
        }
    });
    let end = end.await.expect("the app waits without end");
    (String::from_utf8(got).unwrap(), end, hub)
}

#[tokio::test]
async fn an_idle_upstream_gives_the_app_a_transfer_error() {
    set_idle_timeout_ms(200);
    let op = Attribution::Op(OpId::try_from("a".to_owned()).unwrap());
    for reply in [UNTIL_CLOSE, CHUNKED] {
        // HTTP/1.1 gets chunks, and their end is missing.
        let (got, _, hub) = fetch("1.1", reply, true).await;
        assert!(got.contains("part"), "{got}");
        assert!(!got.ends_with("0\r\n\r\n"), "a cut body looks whole: {got:?}");
        assert_eq!((hub.effects(), hub.settled_open_calls().await), (vec![], 0));
        assert_eq!(*hub.lost_calls.lock().unwrap(), std::slice::from_ref(&op));

        // An HTTP/1.0 body ends with the connection, so only a reset tells.
        let (got, end, _) = fetch("1.0", reply, true).await;
        assert!(end.is_err(), "a cut body looks whole: {got:?} {end:?}");
    }
}

#[tokio::test]
async fn a_close_ends_a_body_until_close() {
    set_idle_timeout_ms(200);
    let (got, _, hub) = fetch("1.1", UNTIL_CLOSE, false).await;
    assert!(got.ends_with("4\r\npart\r\n0\r\n\r\n"), "{got:?}");
    assert_eq!(hub.effects().len(), 1);
    let (got, end, hub) = fetch("1.0", UNTIL_CLOSE, false).await;
    assert!(got.ends_with("\r\n\r\npart"), "{got:?}");
    assert_eq!((end.unwrap(), hub.effects().len()), (0, 1));
}
