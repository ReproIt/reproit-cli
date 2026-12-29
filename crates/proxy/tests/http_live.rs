//! HTTP proxy over real sockets: record through a fake upstream, replay with keep-alive and a
//! 599 divergence, and intercept `CONNECT` with a generated CA that a rustls client trusts.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, TestCa, http_proxy, read_http, scripted, start};
use reproit_proxy::decode_chunked;
use reproit_proxy::{Attribution, Ca, HttpMode, Replayed, Stats};
use reproit_record::{Answer, Body, Call, Effect, Reply};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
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
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    // The body streams, so a chunked upstream body stays chunked for the app.
    let streamed = read_until(&mut client, b"0\r\n\r\n", 5).await.expect("no reply");
    let (head, body) = streamed.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        head,
        "HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked"
    );
    assert_eq!(decode_chunked(body.as_bytes()).unwrap().unwrap().0, b"abc");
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
        trailers: vec![],
    };
    assert_eq!(effect.reply, reply);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.fail_open), (1, 1, 0));

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(http_proxy(HttpMode::Replay, None), &replay_hub).await;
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

/// A replay proxy with a new CA that answers `GET url` with 200 `hi`, and a client tunnel to
/// `authority` through it. Returns the tunnel, the stats, and the CA certificate.
async fn tunnel(url: &str, authority: &str) -> (TcpStream, Arc<Stats>, String) {
    let generated = Ca::generate().unwrap();
    let ca = Ca::from_pem(&generated.cert_pem, &generated.key_pem).unwrap();
    let hub = Arc::new(FakeHub::default());
    let call = Call::Http {
        method: "GET".into(),
        url: url.into(),
        headers: vec![],
        body: Body::default(),
    };
    let answer = Answer::Http {
        status: 200,
        headers: vec![],
        body: Body::Text("hi".into()),
        trailers: vec![],
    };
    hub.answer(&call, Replayed::Answer(answer));
    let (addr, stats) = start(http_proxy(HttpMode::Replay, Some(ca)), &hub).await;
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let connect = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    tcp.write_all(connect.as_bytes()).await.unwrap();
    assert_eq!(read_http(&mut tcp).await, "HTTP/1.1 200 Connection Established\r\n\r\n");
    (tcp, stats, generated.cert_pem)
}

/// A TLS client that trusts only the CA `cert_pem`.
fn tls_client(cert_pem: &str) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

#[tokio::test]
async fn an_app_that_does_not_trust_the_ca_is_counted() {
    // An older CA of the project has the same name. The system roots have other names.
    for roots in [Ca::generate().unwrap().cert_pem, TestCa::new("other.test").pem] {
        let (tcp, stats, _) = tunnel("https://example.test/hello", "example.test:443").await;
        let name = ServerName::try_from("example.test").unwrap();
        tls_client(&roots).connect(name, tcp).await.unwrap_err();
        let counted = async {
            while stats.snapshot().rejected_ca != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), counted).await.unwrap();
    }
}

#[tokio::test]
async fn connect_interception_in_replay() {
    let (tcp, stats, cert_pem) = tunnel("https://example.test/hello", "example.test:443").await;
    let name = ServerName::try_from("example.test").unwrap();
    let mut tls = tls_client(&cert_pem).connect(name, tcp).await.unwrap();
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
    let (mut tcp, stats, _) = tunnel("http://example.test:8080/rates", "example.test:8080").await;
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
            // Read until the proxy closes the upstream socket, which it must do.
            while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
        }
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The app's own timeout fires and it resets the connection.
    client.set_zero_linger().unwrap();
    drop(client);
    // An app that waits gets a 504 after the upstream timeout, far before its own 100 s.
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), read_http(&mut client)).await;
    assert!(reply.expect("no reply from the proxy").starts_with("HTTP/1.1 504"));
    let closed = tokio::time::timeout(Duration::from_secs(5), server).await;
    assert!(closed.is_ok(), "the proxy kept a hung upstream socket open");
    // The client close releases its call, and the 504 the app got is recorded as its reply.
    assert_eq!(hub.settled_open_calls().await, 0, "an attributed call stayed open");
    // The app gave up on the first call, so its capture misses nothing.
    assert_eq!(*hub.lost_calls.lock().unwrap(), []);
    let statuses: Vec<_> = hub.effects().into_iter().map(|(_, e, _)| e.reply).collect();
    assert!(matches!(statuses[..], [Reply::Http { status: 504, .. }]), "{statuses:?}");
}

/// A call that gets no upstream response must end in the engine, or op end waits for it. A 502
/// is recorded as what the app got. A response the proxy cannot follow is relayed raw and only
/// releases the call.
#[tokio::test]
async fn an_attributed_call_ends_when_the_upstream_fails() {
    let closed_port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refused = closed_port.local_addr().unwrap().to_string();
    drop(closed_port);
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&refused).as_bytes()).await.unwrap();
    assert!(read_http(&mut client).await.starts_with("HTTP/1.1 502"));
    assert_eq!(hub.settled_open_calls().await, 0, "the 502 call stayed open");
    let effects = hub.effects();
    assert!(matches!(
        effects[..],
        [(Attribution::Op(_), Effect { reply: Reply::Http { status: 502, .. }, .. }, false)]
    ));
    assert_eq!(stats.snapshot().calls, 1);

    let unfollowable = b"HTTP/1.1 999 Odd\r\n\r\nraw".to_vec();
    let (upstream, _server) = scripted(vec![(b"POST".to_vec(), unfollowable.clone())]).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request(&upstream).as_bytes()).await.unwrap();
    let mut got = vec![0; unfollowable.len()];
    client.read_exact(&mut got).await.unwrap();
    assert_eq!(got, unfollowable, "relayed raw");
    assert_eq!(hub.settled_open_calls().await, 0, "the relayed call stayed open");
    assert_eq!((hub.effects().len(), stats.snapshot().fail_open), (1, 1));
}

/// Reads until the bytes received end with `end`. `None` when that takes over `limit_secs`.
async fn read_until(stream: &mut TcpStream, end: &[u8], limit_secs: u64) -> Option<String> {
    let read = async {
        let mut buf = Vec::new();
        while !buf.ends_with(end) {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.expect("the proxy closed the connection");
            buf.push(byte[0]);
        }
        String::from_utf8(buf).unwrap()
    };
    tokio::time::timeout(Duration::from_secs(limit_secs), read).await.ok()
}

/// An upstream for one request: it reads the head, writes each part after its delay in
/// milliseconds, then closes.
async fn paced(parts: Vec<(u64, Vec<u8>)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            tcp.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        for (delay_ms, bytes) in parts {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            tcp.write_all(&bytes).await.unwrap();
        }
    });
    addr
}

/// The proxy does not hold a response until the upstream closes. Each server-sent event reaches
/// the app as the upstream sends it, also past the upstream timeout, and the whole stream is
/// still recorded.
#[tokio::test]
async fn a_streamed_response_reaches_the_app_as_it_arrives() {
    reproit_proxy::set_upstream_timeout_ms(1000);
    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
    let first = [&head[..], b"data: 1\n\n"].concat();
    let upstream = paced(vec![(0, first), (1500, b"data: 2\n\n".to_vec())]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let get =
        format!("GET http://{upstream}/events HTTP/1.1\r\nHost: x\r\nx-reproit-op: op7\r\n\r\n");
    client.write_all(get.as_bytes()).await.unwrap();
    let early = read_until(&mut client, b"data: 1\n\n\r\n", 1).await;
    assert!(early.is_some(), "the first event waited for the end of the stream");
    let rest = read_until(&mut client, b"0\r\n\r\n", 5).await;
    assert!(rest.expect("the stream did not end").contains("data: 2"));
    assert_eq!(hub.settled_open_calls().await, 0, "the call stayed open");
    let bodies: Vec<_> = hub.effects().into_iter().map(|(_, e, _)| e.reply).collect();
    let want = Body::from_bytes(b"data: 1\n\ndata: 2\n\n");
    assert!(matches!(&bodies[..], [Reply::Http { status: 200, body, .. }] if *body == want));
}

/// A client that closes its write half after the request is not gone, so it still gets its
/// response.
#[tokio::test]
async fn a_client_that_half_closes_still_gets_its_response() {
    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok".to_vec();
    let upstream = paced(vec![(300, reply)]).await;
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &Arc::new(FakeHub::default())).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let get = format!("GET http://{upstream}/x HTTP/1.1\r\nHost: x\r\n\r\n");
    client.write_all(get.as_bytes()).await.unwrap();
    client.shutdown().await.unwrap();
    let mut got = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut got));
    read.await.expect("the proxy kept the connection open").unwrap();
    assert!(got.starts_with("HTTP/1.1 200") && got.ends_with("ok"), "{got:?}");
}

/// A request relayed raw (here an upgrade) must not take the proxy credentials on to the
/// origin. The proxy headers go, and the body framing stays.
#[tokio::test]
async fn a_raw_relayed_request_does_not_send_proxy_headers_on() {
    let request = |host: &str, proxy: &str| {
        format!(
            "POST http://{host}/ws HTTP/1.1\r\nHost: {host}\r\n{proxy}Upgrade: websocket\r\n\
             Connection: Upgrade\r\nContent-Length: 5\r\n\r\nhello"
        )
    };
    let reply = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\n\r\nno".to_vec();
    let placeholder = "127.0.0.1:00000";
    let (upstream, server) =
        scripted(vec![(request(placeholder, "").into_bytes(), reply.clone())]).await;
    let (addr, _) = start(http_proxy(HttpMode::Record, None), &Arc::new(FakeHub::default())).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let proxy = "Proxy-Authorization: Basic c2VjcmV0\r\nProxy-Connection: keep-alive\r\n";
    client.write_all(request(&upstream, proxy).as_bytes()).await.unwrap();
    let mut got = vec![0; reply.len()];
    let read = tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut got));
    read.await.expect("no reply").unwrap();
    assert_eq!(got, reply);
    drop(client);
    let seen = tokio::time::timeout(Duration::from_secs(5), server).await.expect("relay hung");
    assert_eq!(String::from_utf8_lossy(&seen.unwrap()[0]), request(&upstream, ""));
}

/// A streamed body over the frame limit still reaches the app whole, and is not recorded.
#[tokio::test]
async fn a_streamed_body_over_the_limit_is_passed_on_unrecorded() {
    let size = reproit_proxy::MAX_FRAME_BYTES + 1;
    let head = format!("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{size:x}\r\n");
    let body = [head.as_bytes(), &vec![b'x'; size], b"\r\n0\r\n\r\n"].concat();
    let upstream = paced(vec![(0, body)]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let reply = common::get(addr, &format!("http://{upstream}/big")).await;
    assert!(reply.starts_with("HTTP/1.1 200") && reply.ends_with("\r\n0\r\n\r\n"));
    assert_eq!(reply.bytes().filter(|&b| b == b'x').count(), size);
    assert_eq!((hub.effects().len(), stats.snapshot().fail_open), (0, 1));
}
