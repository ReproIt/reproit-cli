//! HTTP record mode with heads that the parser refuses, and the order of the record and the
//! reply. Servers accept a Latin-1 header value and more than 128 headers, so the proxy must
//! pass such a request on, to the right host, and without the headers meant for the proxy.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use common::{FakeHub, TestCa, http_proxy, start};
use reproit_proxy::{Attribution, Ca, HttpMode, HttpProxy, HttpUpstreamTls, Hub, Replayed};
use reproit_record::{Call, Effect, OpId, Protocol};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const BOUND: Duration = Duration::from_secs(5);

async fn head(io: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        let byte = timeout(BOUND, io.read_u8()).await.expect("no whole head");
        buf.push(byte.unwrap_or_else(|_| panic!("cut: {}", String::from_utf8_lossy(&buf))));
    }
    buf
}

/// An upstream that sends each request head to the channel, reads a body of `body` bytes, and
/// answers `reply`.
async fn upstream(
    tls: Option<TlsAcceptor>,
    body: usize,
    reply: &'static [u8],
) -> (SocketAddr, mpsc::UnboundedReceiver<Vec<u8>>) {
    async fn serve(
        mut io: impl AsyncRead + AsyncWrite + Unpin,
        seen: mpsc::UnboundedSender<Vec<u8>>,
        body: usize,
        reply: &[u8],
    ) {
        let mut request = head(&mut io).await;
        let mut rest = vec![0; body];
        io.read_exact(&mut rest).await.unwrap();
        request.extend(rest);
        seen.send(request).unwrap();
        io.write_all(reply).await.unwrap();
        let _ = io.shutdown().await;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (seen, requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (tls, seen) = (tls.clone(), seen.clone());
            tokio::spawn(async move {
                match tls {
                    Some(tls) => serve(tls.accept(tcp).await.unwrap(), seen, body, reply).await,
                    None => serve(tcp, seen, body, reply).await,
                }
            });
        }
    });
    (addr, requests)
}

const OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

/// Header lines that the parser refuses: a Latin-1 value, and 130 headers.
fn refused() -> [Vec<u8>; 2] {
    let many: String =
        (0..130).flat_map(|i| ["X-H".into(), i.to_string(), ": v\r\n".into()]).collect();
    [b"X-Name: Jos\xe9\r\n".to_vec(), many.into_bytes()]
}

fn op(id: &str) -> Attribution {
    Attribution::Op(OpId::try_from(id.to_owned()).unwrap())
}

fn contains(all: &[u8], part: &[u8]) -> bool {
    all.windows(part.len()).any(|window| window == part)
}

/// Checks a request that upstream got: the app's header bytes, its body, and no proxy header.
fn assert_relayed(got: &[u8], lines: &[u8]) {
    let text = String::from_utf8_lossy(got).to_ascii_lowercase();
    assert!(text.starts_with("post /a?b=1 http/1.1\r\n"), "{text}");
    assert!(contains(got, lines), "{text}");
    assert!(got.ends_with(b"\r\n\r\nhello"), "{text}");
    // The trace is for the next service, which the app chose with `internal_hosts`.
    assert_eq!(text.matches("x-reproit-").count(), text.matches("x-reproit-trace: t").count());
    for ours in ["proxy-", "secret"] {
        assert!(!text.contains(ours), "{ours} in {text}");
    }
}

#[tokio::test]
async fn a_refused_request_head_reaches_its_upstream_and_the_next_request_its_own() {
    for lines in refused() {
        let hub = Arc::new(FakeHub::default());
        let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
        let (first, mut first_seen) = upstream(None, 5, OK).await;
        let (second, mut second_seen) = upstream(None, 0, OK).await;
        let mut app = TcpStream::connect(addr).await.unwrap();
        let start = format!("POST http://{first}/a?b=1 HTTP/1.1\r\nHost: {first}\r\n");
        let ours = "Proxy-Authorization: Basic secret\r\nProxy-Connection: keep-alive\r\n\
                    x-reproit-op: a\r\nx-reproit-trace: t\r\nContent-Length: 5\r\n\r\nhello";
        app.write_all(&[start.as_bytes(), &lines, ours.as_bytes()].concat()).await.unwrap();
        assert!(timeout(BOUND, common::read_http(&mut app)).await.unwrap().ends_with("ok"));
        assert_relayed(&first_seen.recv().await.unwrap(), &lines);

        // The same connection, with a request to another host.
        let next = format!("GET http://{second}/2 HTTP/1.1\r\nHost: x\r\nx-reproit-op: b\r\n\r\n");
        app.write_all(next.as_bytes()).await.unwrap();
        assert!(timeout(BOUND, common::read_http(&mut app)).await.unwrap().ends_with("ok"));
        assert!(second_seen.recv().await.unwrap().starts_with(b"GET /2 "));
        assert!(first_seen.try_recv().is_err(), "a request for another host");

        assert_eq!(hub.settled_open_calls().await, 0);
        assert_eq!(*hub.lost_calls.lock().unwrap(), [op("a")]);
        let recorded: Vec<_> = hub.effects().into_iter().map(|(at, ..)| at).collect();
        assert_eq!((recorded, stats.snapshot().fail_open), (vec![op("b")], 1));
    }
}

#[tokio::test]
async fn a_refused_request_head_inside_a_tunnel_reaches_its_upstream() {
    let ca = TestCa::new("127.0.0.1");
    for lines in refused() {
        let (upstream, mut seen) = upstream(Some(ca.acceptor()), 5, OK).await;
        let hub = Arc::new(FakeHub::default());
        let proxy_ca = Ca::generate().unwrap();
        let pem = proxy_ca.cert_pem.clone();
        let tls = HttpUpstreamTls::new(ca.pem.as_bytes()).unwrap();
        let proxy = HttpProxy {
            upstream_tls: Some(Arc::new(tls)),
            ..http_proxy(HttpMode::Record, Some(Ca::from_pem(&pem, &proxy_ca.key_pem).unwrap()))
        };
        let (addr, _) = start(proxy, &hub).await;
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let connect = format!("CONNECT {upstream} HTTP/1.1\r\nHost: {upstream}\r\n\r\n");
        tcp.write_all(connect.as_bytes()).await.unwrap();
        assert!(head(&mut tcp).await.starts_with(b"HTTP/1.1 200"));
        let mut app = tls_client(&pem).connect(localhost(), tcp).await.unwrap();
        let start = format!("POST /a?b=1 HTTP/1.1\r\nHost: {upstream}\r\nx-reproit-op: a\r\n");
        let end = b"Content-Length: 5\r\n\r\nhello";
        app.write_all(&[start.as_bytes(), &lines, end].concat()).await.unwrap();
        assert!(timeout(BOUND, common::read_http(&mut app)).await.unwrap().ends_with("ok"));
        assert_relayed(&seen.recv().await.unwrap(), &lines);
        assert_eq!(*hub.lost_calls.lock().unwrap(), [op("a")]);
    }
}

fn localhost() -> ServerName<'static> {
    ServerName::try_from("127.0.0.1").unwrap()
}

fn tls_client(ca_pem: &str) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca_pem.as_bytes()).unwrap()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

#[tokio::test]
async fn a_refused_response_head_reaches_the_app_with_its_bytes() {
    const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nX-Name: Jos\xe9\r\ncontent-length: 2\r\n\r\nok";
    let (upstream, _seen) = upstream(None, 0, REPLY).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    let request = format!("GET http://{upstream}/ HTTP/1.1\r\nHost: x\r\nx-reproit-op: a\r\n\r\n");
    app.write_all(request.as_bytes()).await.unwrap();
    let got = head(&mut app).await;
    assert!(contains(&got, b"X-Name: Jos\xe9\r\n"), "{}", String::from_utf8_lossy(&got));
    let mut body = [0; 2];
    app.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"ok");
    assert_eq!((hub.effects(), stats.snapshot().fail_open), (vec![], 1));
    assert_eq!(*hub.lost_calls.lock().unwrap(), [op("a")]);
}

#[tokio::test]
async fn a_head_over_the_limit_and_bytes_that_are_not_http_end_the_connection() {
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    // One byte over the limit and no end yet, so the proxy has read all when it answers.
    let start = "GET http://127.0.0.1:1/ HTTP/1.1\r\nX: ";
    let long = format!("{start}{}", "x".repeat((64 << 10) + 1 - start.len()));
    for (send, want) in [(long.as_bytes(), "HTTP/1.1 431"), (b"\x16\x03\x01 no http\r\n\r\n", "")] {
        let mut app = TcpStream::connect(addr).await.unwrap();
        app.write_all(send).await.unwrap();
        let mut got = Vec::new();
        // The proxy can close before it read all, which is a reset.
        let _ = timeout(BOUND, app.read_to_end(&mut got))
            .await
            .unwrap_or_else(|_| panic!("the connection stays open: {want}"));
        let got = String::from_utf8_lossy(&got);
        assert!(got.starts_with(want) && got.is_empty() == want.is_empty(), "{want}: {got}");
    }
}

/// Counts the records, and takes long for each.
#[derive(Default)]
struct SlowHub(AtomicUsize);

impl Hub for SlowHub {
    fn attribute(&self, _: Protocol, _: Option<&OpId>) -> Attribution {
        Attribution::Boot
    }

    fn record(&self, _: Attribution, _: Effect, _: bool) {
        std::thread::sleep(Duration::from_millis(100));
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn replay(&self, _: &Call) -> Option<Replayed> {
        None
    }
}

/// An op can end as soon as the app has its last reply. A call recorded after that is missing
/// from the capture, or drops it as incomplete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_is_recorded_before_the_app_can_see_the_end_of_its_reply() {
    let hub = Arc::new(SlowHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut calls = 0;
    let replies: [&'static [u8]; 3] =
        [OK, b"HTTP/1.1 204 No Content\r\n\r\n", b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"];
    for reply in replies {
        let (upstream, _seen) = upstream(None, 0, reply).await;
        let mut app = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET http://{upstream}/ HTTP/1.1\r\nHost: x\r\n\r\n");
        app.write_all(request.as_bytes()).await.unwrap();
        common::read_http(&mut app).await;
        calls += 1;
        assert_eq!(hub.0.load(Ordering::SeqCst), calls, "{}", String::from_utf8_lossy(reply));
    }
    for body in ["", "ok"] {
        let upstream = h2_upstream(body).await;
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        tokio::spawn(async move { drop(conn.await) });
        let request = http::Request::get(format!("http://{upstream}/")).body(()).unwrap();
        let (response, _) = send.send_request(request, true).unwrap();
        let mut rx = timeout(BOUND, response).await.unwrap().unwrap().into_body();
        while let Some(data) = timeout(BOUND, rx.data()).await.unwrap() {
            data.unwrap();
        }
        calls += 1;
        assert_eq!(hub.0.load(Ordering::SeqCst), calls, "HTTP/2 with body {body:?}");
    }
}

/// An h2c upstream that answers each stream with `body`.
async fn h2_upstream(body: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut conn = h2::server::handshake(tcp).await.unwrap();
        while let Some(Ok((_, mut respond))) = conn.accept().await {
            let mut tx = respond.send_response(http::Response::new(()), body.is_empty()).unwrap();
            if !body.is_empty() {
                tx.send_data(Bytes::from_static(body.as_bytes()), true).unwrap();
            }
        }
    });
    addr
}
