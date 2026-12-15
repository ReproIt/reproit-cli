//! HTTP proxy over real sockets: record through a fake upstream, replay with keep-alive and a
//! 599 divergence, and intercept `CONNECT` with a generated CA that a rustls client trusts.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, read_http, scripted, start};
use reproit_proxy::{Attribution, Ca, HttpMode, HttpProxy, Replayed, WireProxy};
use reproit_record::{Answer, Body, Call, Reply};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

fn request(upstream: &str) -> String {
    format!(
        "POST http://{upstream}/items?b=2&a=1 HTTP/1.1\r\nHost: {upstream}\r\nx-reproit-op: op7\r\n\
         Content-Length: 5\r\nProxy-Connection: keep-alive\r\n\r\nhello"
    )
}

const RESPONSE: &str =
    "HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\ncontent-length: 3\r\n\r\nabc";

#[tokio::test]
async fn record_then_replay() {
    let upstream_reply = "HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\n\
                          Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
    // The upstream address is known only after binding, so the expected request is built from
    // a placeholder of the same length and checked after the run.
    let placeholder = "127.0.0.1:00000";
    let forwarded = |host: &str| {
        format!(
            "POST /items?b=2&a=1 HTTP/1.1\r\nHost: {host}\r\nconnection: close\r\n\
             content-length: 5\r\n\r\nhello"
        )
    };
    let (upstream, server) =
        scripted(vec![(forwarded(placeholder).into_bytes(), upstream_reply.as_bytes().to_vec())])
            .await;
    assert_eq!(upstream.len(), placeholder.len(), "ephemeral ports have five digits");
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) =
        start(HttpProxy { mode: HttpMode::Record, ca: None, routes: Arc::new([]) }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    assert_eq!(read_http(&mut client).await, RESPONSE);
    drop(client);
    let got = server.await.unwrap();
    assert_eq!(String::from_utf8(got[0].clone()).unwrap(), forwarded(&upstream));

    let effects = hub.effects();
    assert_eq!(effects.len(), 1);
    let (attribution, effect, support) = &effects[0];
    assert_eq!(attribution, &Attribution::Op("op7".to_owned().try_into().unwrap()));
    assert!(!support);
    let headers = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
    };
    let call = Call::Http {
        method: "POST".into(),
        url: format!("http://{upstream}/items?b=2&a=1"),
        headers: headers(&[("Host", &upstream), ("Content-Length", "5")]),
        body: Body::Text("hello".into()),
    };
    assert_eq!(effect.call, call);
    let reply = Reply::Http {
        status: 201,
        headers: headers(&[("content-type", "text/plain")]),
        body: Body::Text("abc".into()),
    };
    assert_eq!(effect.reply, reply);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.fail_open), (1, 1, 0));

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) =
        start(HttpProxy { mode: HttpMode::Replay, ca: None, routes: Arc::new([]) }, &replay_hub)
            .await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    assert_eq!(read_http(&mut client).await, RESPONSE);
    // Same connection (keep-alive): an unknown call diverges, then `Connection: close` ends it.
    let unknown = format!("GET http://{upstream}/other HTTP/1.1\r\nHost: {upstream}\r\n\r\n");
    client.write_all(unknown.as_bytes()).await.unwrap();
    let diverged = "HTTP/1.1 599 Reproit Diverged\r\ncontent-type: application/json\r\n\
                    content-length: 22\r\n\r\n{\"reproit\":\"diverged\"}";
    assert_eq!(read_http(&mut client).await, diverged);
    let closing = request(&upstream).replace("Proxy-Connection: keep-alive", "Connection: close");
    client.write_all(closing.as_bytes()).await.unwrap();
    let mut rest = String::new();
    client.read_to_string(&mut rest).await.unwrap();
    assert_eq!(rest, RESPONSE, "the proxy closes after a Connection: close request");
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 1, 3));
}

#[tokio::test]
async fn connect_interception_in_replay() {
    let generated = Ca::generate().unwrap();
    let ca = Ca::from_pem(&generated.cert_pem, &generated.key_pem).unwrap();
    let hub = Arc::new(FakeHub::default());
    let call = Call::Http {
        method: "GET".into(),
        url: "https://example.test/hello".into(),
        headers: vec![],
        body: Body::default(),
    };
    let answer = Answer::Http { status: 200, headers: vec![], body: Body::Text("hi".into()) };
    hub.answer(&call, Replayed::Answer(answer));
    let proxy = HttpProxy { mode: HttpMode::Replay, ca: Some(Arc::new(ca)), routes: Arc::new([]) };
    let (addr, stats) = start(proxy, &hub).await;

    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(read_http(&mut tcp).await, "HTTP/1.1 200 Connection Established\r\n\r\n");

    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(generated.cert_pem.as_bytes()).unwrap()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("example.test").unwrap();
    let mut tls = TlsConnector::from(Arc::new(config)).connect(name, tcp).await.unwrap();
    tls.write_all(b"GET /hello HTTP/1.1\r\nHost: example.test\r\n\r\n").await.unwrap();
    assert_eq!(read_http(&mut tls).await, "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    tls.write_all(b"GET /nope HTTP/1.1\r\nHost: example.test\r\n\r\n").await.unwrap();
    assert!(read_http(&mut tls).await.starts_with("HTTP/1.1 599 "));
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.divergent_replies), (0, 2, 1));
}

#[tokio::test]
async fn plain_http_inside_an_intercepted_connect_is_served() {
    // Node 24's fetch tunnels an http:// URL through CONNECT and then speaks plain HTTP.
    let generated = Ca::generate().unwrap();
    let ca = Ca::from_pem(&generated.cert_pem, &generated.key_pem).unwrap();
    let hub = Arc::new(FakeHub::default());
    let call = Call::Http {
        method: "GET".into(),
        url: "http://example.test:8080/rates".into(),
        headers: vec![],
        body: Body::default(),
    };
    let answer = Answer::Http { status: 200, headers: vec![], body: Body::Text("hi".into()) };
    hub.answer(&call, Replayed::Answer(answer));
    let proxy = HttpProxy { mode: HttpMode::Replay, ca: Some(Arc::new(ca)), routes: Arc::new([]) };
    let (addr, stats) = start(proxy, &hub).await;
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(b"CONNECT example.test:8080 HTTP/1.1\r\nHost: example.test:8080\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(read_http(&mut tcp).await, "HTTP/1.1 200 Connection Established\r\n\r\n");
    tcp.write_all(b"GET /rates HTTP/1.1\r\nHost: example.test:8080\r\n\r\n").await.unwrap();
    assert_eq!(read_http(&mut tcp).await, "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.divergent_replies), (0, 1, 0));
}

#[tokio::test]
async fn a_hung_upstream_ends_when_the_client_gives_up_or_at_the_upstream_timeout() {
    reproit_proxy::set_upstream_timeout_ms(1000);
    // An upstream that reads each request and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            // Read until the proxy closes the upstream socket. Before the fix it never did.
            while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
        }
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) =
        start(HttpProxy { mode: HttpMode::Record, ca: None, routes: Arc::new([]) }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The app's own timeout fires and it closes the connection.
    drop(client);
    // An app that waits gets a 504 after the upstream timeout, far before its own 100 s.
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), read_http(&mut client)).await;
    assert!(reply.expect("no reply from the proxy").starts_with("HTTP/1.1 504"));
    let closed = tokio::time::timeout(Duration::from_secs(5), server).await;
    assert!(closed.is_ok(), "the proxy kept a hung upstream socket open");
}

#[tokio::test]
async fn a_connection_over_the_cap_is_closed_at_once() {
    let hub = Arc::new(FakeHub::default());
    let (addr, _) =
        start(HttpProxy { mode: HttpMode::Record, ca: None, routes: Arc::new([]) }, &hub).await;
    let mut held = Vec::new();
    for _ in 0..<HttpProxy as WireProxy>::MAX_CONNECTIONS {
        held.push(TcpStream::connect(addr).await.unwrap());
    }
    let mut extra = TcpStream::connect(addr).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(5), extra.read(&mut [0u8; 1])).await;
    assert_eq!(read.expect("the proxy held a connection over the cap").unwrap(), 0);
}
