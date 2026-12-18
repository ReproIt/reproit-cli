//! The HTTP proxy against a private-CA HTTPS upstream (`[proxy] upstream_ca`), and the
//! connection cap: connections over it are relayed without recording and never dropped.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, TestCa, get, http_proxy, read_http, start};
use reproit_proxy::{HttpMode, HttpProxy, HttpUpstreamTls, WireProxy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Barrier;

const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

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
    let proxy = HttpProxy { upstream_tls: Some(tls), ..http_proxy(HttpMode::Record, None) };
    let (addr, stats) = start(proxy, &hub).await;
    assert!(get(addr, &url).await.starts_with("HTTP/1.1 200"));
    assert_eq!(hub.effects().len(), 1, "the call is recorded");
    assert_eq!(stats.snapshot().calls, 1);

    // Without the CA the proxy still refuses an upstream that the public roots do not vouch for.
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &Arc::new(FakeHub::default())).await;
    assert!(get(addr, &url).await.starts_with("HTTP/1.1 502"));
}

#[test]
fn an_upstream_ca_without_a_certificate_is_an_error() {
    for pem in [&b""[..], b"not a certificate"] {
        let err = HttpUpstreamTls::new(pem).unwrap_err().to_string();
        assert!(err.contains("no certificate"), "{err}");
    }
}

/// A keep-alive HTTP server whose every response body is `name`. As real servers do, it ends
/// the connection after a request with `connection: close` and says so in the response.
async fn named_server(name: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while tcp.read_exact(&mut byte).await.is_ok() {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        let close = String::from_utf8_lossy(&head)
                            .to_ascii_lowercase()
                            .contains("connection: close");
                        let field = if close { "connection: close\r\n" } else { "" };
                        let reply = format!("HTTP/1.1 200 OK\r\n{field}content-length: 1\r\n\r\n");
                        let _ = tcp.write_all(format!("{reply}{name}").as_bytes()).await;
                        if close {
                            return;
                        }
                        head.clear();
                    }
                }
            });
        }
    });
    addr
}

/// Regression: a request relayed raw over the connection cap pinned its client connection to
/// that upstream, so a keep-alive client's next request for another host went to the first one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_overflow_connection_sends_each_request_to_its_own_host() {
    let (a, b) = (named_server("A").await, named_server("B").await);
    let (addr, stats) =
        start(http_proxy(HttpMode::Record, None), &Arc::new(FakeHub::default())).await;
    // Idle clients hold every recording slot, so the next connections are relayed.
    let mut idle = Vec::new();
    for _ in 0..<HttpProxy as WireProxy>::MAX_CONNECTIONS {
        idle.push(TcpStream::connect(addr).await.unwrap());
    }
    // A keep-alive client reuses its proxy socket for any host until a response says close.
    let mut client = TcpStream::connect(addr).await.unwrap();
    for (host, want) in [(&a, "A"), (&b, "B")] {
        let request = format!("GET http://{host}/x HTTP/1.1\r\nHost: {host}\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), read_http(&mut client));
        let reply = reply.await.expect("no reply");
        assert!(reply.ends_with(want), "a request for {want} got {reply:?}");
        if reply.contains("connection: close") {
            client = TcpStream::connect(addr).await.unwrap();
        }
    }
    assert_eq!(stats.snapshot().fail_open, 2, "both requests were relayed");
    drop(idle);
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
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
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
