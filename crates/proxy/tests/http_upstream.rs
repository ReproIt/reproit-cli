//! The HTTP proxy against a private-CA HTTPS upstream (`[proxy] upstream_ca`), and the
//! connection cap: connections over it are relayed without recording and never dropped.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, TestCa, get, start};
use reproit_proxy::{HttpMode, HttpProxy, HttpUpstreamTls, WireProxy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

fn record_proxy(upstream_tls: Option<Arc<HttpUpstreamTls>>) -> HttpProxy {
    HttpProxy { mode: HttpMode::Record, ca: None, routes: Arc::new([]), upstream_tls }
}

/// A private CA (PEM) and an HTTPS server on `localhost` with a leaf that the CA signed.
async fn private_ca_server() -> (String, u16) {
    let ca = TestCa::new("localhost");
    let acceptor = ca.acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut buf = [0u8; 1024];
                let _ = tls.read(&mut buf).await;
                let _ = tls.write_all(REPLY).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (ca.pem, port)
}

#[tokio::test]
async fn a_private_ca_https_upstream_works_with_upstream_ca() {
    let (ca_pem, port) = private_ca_server().await;
    let url = format!("https://localhost:{port}/x");
    let tls = Arc::new(HttpUpstreamTls::new(ca_pem.as_bytes()).unwrap());
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(record_proxy(Some(tls)), &hub).await;
    assert!(get(addr, &url).await.starts_with("HTTP/1.1 200"));
    assert_eq!(hub.effects().len(), 1, "the call is recorded");
    assert_eq!(stats.snapshot().calls, 1);

    // Without the CA the proxy still refuses an upstream that the public roots do not vouch for.
    let (addr, _) = start(record_proxy(None), &Arc::new(FakeHub::default())).await;
    assert!(get(addr, &url).await.starts_with("HTTP/1.1 502"));
}

#[test]
fn an_upstream_ca_without_a_certificate_is_an_error() {
    for pem in [&b""[..], b"not a certificate"] {
        let err = HttpUpstreamTls::new(pem).unwrap_err().to_string();
        assert!(err.contains("no certificate"), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_over_the_cap_are_relayed_unrecorded_not_dropped() {
    let calls = <HttpProxy as WireProxy>::MAX_CONNECTIONS + 88;
    // Every call is open at once: the upstream answers only after all of them arrived.
    let gate = Arc::new(Barrier::new(calls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8; 1];
                    if tcp.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                gate.wait().await;
                let _ = tcp.write_all(REPLY).await;
            });
        }
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(record_proxy(None), &hub).await;
    let url = format!("http://{upstream}/x");
    let tasks: Vec<_> = (0..calls)
        .map(|_| {
            let url = url.clone();
            tokio::spawn(async move { get(addr, &url).await })
        })
        .collect();
    let all = async {
        let mut replies = Vec::new();
        for task in tasks {
            replies.push(task.await.unwrap());
        }
        replies
    };
    let replies = tokio::time::timeout(Duration::from_secs(60), all).await.expect("calls hung");
    let ok = replies.iter().filter(|r| r.starts_with("HTTP/1.1 200")).count();
    assert_eq!(ok, calls, "every call must succeed");
    let snap = stats.snapshot();
    assert!(snap.fail_open >= 88, "fail_open was {}", snap.fail_open);
    assert!(hub.effects().len() <= <HttpProxy as WireProxy>::MAX_CONNECTIONS);
}
