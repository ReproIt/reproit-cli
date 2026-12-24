//! HTTP/2 through the HTTP proxy: h2c and TLS ALPN `h2`, record then offline replay, gRPC with
//! a binary protobuf message and `grpc-status` trailers, and fail open on a stream over the
//! frame limit and on a bad first frame.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use common::{FakeHub, TestCa, http_proxy, start};
use h2::client::SendRequest;
use h2::{RecvStream, SendStream};
use http::{HeaderMap, Request, Response};
use reproit_proxy::{
    Attribution, Ca, GeneratedCa, HttpMode, HttpProxy, HttpUpstreamTls, Replayed, Route,
};
use reproit_record::{Answer, Body, Call, Effect, OpId, Protocol, Reply};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// A protobuf message: field 1 `"item-7"`, field 2 varint 300, field 3 bytes `ff fe`, which are
/// not UTF-8.
const PROTO: &[u8] = b"\x0a\x06item-7\x10\xac\x02\x1a\x02\xff\xfe";
const BIG: usize = 5 * 1024 * 1024;
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// A gRPC message frame: no compression, a 4-byte length, the message.
fn grpc_frame(message: &[u8]) -> Bytes {
    let len = u32::try_from(message.len()).unwrap().to_be_bytes();
    [&[0u8][..], &len, message].concat().into()
}

/// Sends `data` as flow control allows. False when the peer reset the stream.
async fn send_all(tx: &mut SendStream<Bytes>, mut data: Bytes) -> bool {
    while !data.is_empty() {
        tx.reserve_capacity(data.len());
        match std::future::poll_fn(|cx| tx.poll_capacity(cx)).await {
            Some(Ok(n)) => drop(tx.send_data(data.split_to(n.min(data.len())), false)),
            _ => return false,
        }
    }
    true
}

async fn read_body(rx: &mut RecvStream) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = rx.data().await {
        let chunk = chunk.unwrap();
        rx.flow_control().release_capacity(chunk.len()).unwrap();
        body.extend_from_slice(&chunk);
    }
    body
}

/// The upstream gRPC service. `Get` answers the request message reversed with status 0,
/// `Missing` answers status 5 in trailers, and any other path echoes the body.
async fn serve_stream(req: Request<RecvStream>, mut respond: h2::server::SendResponse<Bytes>) {
    let (parts, mut rx) = req.into_parts();
    let body = read_body(&mut rx).await;
    assert!(!parts.headers.contains_key("x-reproit-op"), "the op tag stays in the proxy");
    let mut head = Response::new(());
    head.headers_mut().insert("content-type", "application/grpc".parse().unwrap());
    let mut tx = respond.send_response(head, false).unwrap();
    let mut trailers = HeaderMap::new();
    match parts.uri.path() {
        "/shop.Items/Get" => {
            assert_eq!(parts.headers["te"], "trailers");
            let mut message = body[5..].to_vec();
            message.reverse();
            send_all(&mut tx, grpc_frame(&message)).await;
            trailers.insert("grpc-status", "0".parse().unwrap());
        }
        "/shop.Items/Missing" => {
            trailers.insert("grpc-status", "5".parse().unwrap());
            trailers.insert("grpc-message", "item%207%20not%20found".parse().unwrap());
        }
        _ => drop(send_all(&mut tx, body.into()).await),
    }
    if trailers.is_empty() {
        tx.send_data(Bytes::new(), true).unwrap();
    } else {
        tx.send_trailers(trailers).unwrap();
    }
}

async fn serve_h2(io: impl AsyncRead + AsyncWrite + Unpin) {
    let Ok(mut conn) = h2::server::handshake(io).await else { return };
    while let Some(Ok((req, respond))) = conn.accept().await {
        tokio::spawn(serve_stream(req, respond));
    }
}

/// An HTTP/2 upstream, h2c or TLS. Aborting the task closes its listener.
async fn upstream(tls: Option<TlsAcceptor>) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = tls.clone();
            tokio::spawn(async move {
                match tls {
                    Some(tls) => {
                        if let Ok(io) = tls.accept(tcp).await {
                            serve_h2(io).await;
                        }
                    }
                    None => serve_h2(tcp).await,
                }
            });
        }
    });
    (addr, task)
}

/// A proxy that intercepts `CONNECT` with `ca` and trusts `upstream_ca` for HTTPS origins.
fn proxy(mode: HttpMode, ca: &GeneratedCa, upstream_ca: Option<&str>) -> HttpProxy {
    let upstream_tls =
        upstream_ca.map(|pem| Arc::new(HttpUpstreamTls::new(pem.as_bytes()).unwrap()));
    let ca = Some(Arc::new(Ca::from_pem(&ca.cert_pem, &ca.key_pem).unwrap()));
    HttpProxy { mode, ca, routes: Arc::new([]), upstream_tls }
}

async fn tunnel(proxy: SocketAddr, authority: &str) -> TcpStream {
    let mut tcp = TcpStream::connect(proxy).await.unwrap();
    let connect = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    tcp.write_all(connect.as_bytes()).await.unwrap();
    let mut reply = vec![0; ESTABLISHED.len()];
    tcp.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, ESTABLISHED);
    tcp
}

/// TLS to the proxy's leaf for `localhost`, offering `h2` and `http/1.1`. Returns the ALPN pick.
async fn tls(
    tcp: TcpStream,
    ca_pem: &str,
) -> (tokio_rustls::client::TlsStream<TcpStream>, Option<Vec<u8>>) {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca_pem.as_bytes()).unwrap()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let name = ServerName::try_from("localhost").unwrap();
    let stream = TlsConnector::from(Arc::new(config)).connect(name, tcp).await.unwrap();
    let alpn = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
    (stream, alpn)
}

async fn client(io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) -> SendRequest<Bytes> {
    let (send, conn) = h2::client::handshake(io).await.unwrap();
    tokio::spawn(async move { drop(conn.await) });
    send
}

#[derive(Debug, PartialEq)]
struct Got {
    status: u16,
    body: Vec<u8>,
    trailers: HeaderMap,
}

/// One gRPC-style POST, tagged with op `op7`. The body is sent while the response is read.
async fn call(send: &SendRequest<Bytes>, uri: &str, body: Bytes) -> Got {
    let req = Request::post(uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("x-reproit-op", "op7")
        .body(())
        .unwrap();
    let mut send = send.clone().ready().await.unwrap();
    let (head, mut tx) = send.send_request(req, false).unwrap();
    let request = async {
        if send_all(&mut tx, body).await {
            drop(tx.send_data(Bytes::new(), true));
        }
    };
    let response = async {
        let (parts, mut rx) = head.await.unwrap().into_parts();
        let body = read_body(&mut rx).await;
        let trailers = rx.trailers().await.unwrap().unwrap_or_default();
        Got { status: parts.status.as_u16(), body, trailers }
    };
    tokio::join!(request, response).1
}

/// The `Get` and `Missing` calls of the gRPC service at `base`, checked.
async fn grpc_calls(send: &SendRequest<Bytes>, base: &str) -> (Got, Got) {
    let get = call(send, &format!("{base}/shop.Items/Get"), grpc_frame(PROTO)).await;
    let mut reversed = PROTO.to_vec();
    reversed.reverse();
    assert_eq!((get.status, &get.body[..]), (200, &grpc_frame(&reversed)[..]));
    assert_eq!(get.trailers["grpc-status"], "0");
    let missing = call(send, &format!("{base}/shop.Items/Missing"), grpc_frame(b"")).await;
    assert_eq!((missing.status, missing.body.len()), (200, 0));
    assert_eq!(missing.trailers["grpc-status"], "5");
    assert_eq!(missing.trailers["grpc-message"], "item%207%20not%20found");
    (get, missing)
}

/// Checks the two recorded gRPC effects: op `op7`, keyed like HTTP/1.1, binary bodies exact,
/// and the trailers kept.
fn check_effects(effects: &[(Attribution, Effect, bool)], base: &str) {
    assert_eq!(effects.len(), 2);
    for (attribution, effect, support) in effects {
        assert!(matches!(attribution, Attribution::Op(op) if op.to_string() == "op7"));
        assert!(!support);
        let Call::Http { method, headers, .. } = &effect.call else { panic!("{effect:?}") };
        assert_eq!(method, "POST");
        assert!(headers.iter().all(|(name, _)| name != "x-reproit-op"));
    }
    let Call::Http { url, body, .. } = &effects[0].1.call else { unreachable!() };
    assert_eq!(*url, format!("{base}/shop.Items/Get"));
    assert_eq!(body.to_bytes().unwrap(), grpc_frame(PROTO));
    let Reply::Http { status: 200, body, trailers, .. } = &effects[0].1.reply else {
        panic!("{:?}", effects[0].1.reply)
    };
    assert!(matches!(body, Body::B64(_)), "a binary message is kept exact");
    assert_eq!(*trailers, [("grpc-status".to_owned(), "0".to_owned())]);
    let Reply::Http { trailers, .. } = &effects[1].1.reply else { unreachable!() };
    assert!(trailers.contains(&("grpc-status".to_owned(), "5".to_owned())));
    assert!(trailers.contains(&("grpc-message".to_owned(), "item%207%20not%20found".to_owned())));
}

#[tokio::test]
async fn h2c_grpc_records_and_replays_offline_with_trailers() {
    let (up, server) = upstream(None).await;
    let (authority, base) = (up.to_string(), format!("http://{up}"));
    let ca = Ca::generate().unwrap();
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(proxy(HttpMode::Record, &ca, None), &hub).await;
    // h2c with prior knowledge inside `CONNECT`, as gRPC clients send it through a proxy.
    let got = grpc_calls(&client(tunnel(addr, &authority).await).await, &base).await;
    check_effects(&hub.effects(), &base);
    assert_eq!(hub.settled_open_calls().await, 0);
    server.abort();
    let replay = FakeHub::replaying(&hub);
    let (addr, stats) = start(proxy(HttpMode::Replay, &ca, None), &replay).await;
    let tunneled = grpc_calls(&client(tunnel(addr, &authority).await).await, &base).await;
    // h2c straight to the proxy port, with the origin in the request's authority.
    let direct = client(TcpStream::connect(addr).await.unwrap()).await;
    let direct = grpc_calls(&direct, &base).await;
    assert_eq!((&tunneled, &direct), (&got, &got));
    let stats = stats.snapshot();
    assert_eq!((stats.upstream_connects, stats.divergent_replies, stats.calls), (0, 0, 4));
}

#[tokio::test]
async fn tls_alpn_h2_records_and_replays_offline() {
    let origin_ca = TestCa::new("localhost");
    let (up, server) = upstream(Some(origin_ca.acceptor_alpn(&[b"h2"]))).await;
    let authority = format!("localhost:{}", up.port());
    let base = format!("https://{authority}");
    let ca = Ca::generate().unwrap();
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(proxy(HttpMode::Record, &ca, Some(&origin_ca.pem)), &hub).await;
    let (stream, alpn) = tls(tunnel(addr, &authority).await, &ca.cert_pem).await;
    assert_eq!(alpn.as_deref(), Some(&b"h2"[..]));
    let got = grpc_calls(&client(stream).await, &base).await;
    check_effects(&hub.effects(), &base);
    server.abort();
    let replay = FakeHub::replaying(&hub);
    let (addr, stats) = start(proxy(HttpMode::Replay, &ca, None), &replay).await;
    let (stream, alpn) = tls(tunnel(addr, &authority).await, &ca.cert_pem).await;
    assert_eq!(alpn.as_deref(), Some(&b"h2"[..]));
    assert_eq!(grpc_calls(&client(stream).await, &base).await, got);
    let stats = stats.snapshot();
    assert_eq!((stats.upstream_connects, stats.divergent_replies), (0, 0));
}

#[tokio::test]
async fn an_origin_without_h2_keeps_the_app_on_http1() {
    let origin_ca = TestCa::new("localhost");
    let (up, _server) = upstream(Some(origin_ca.acceptor())).await;
    let ca = Ca::generate().unwrap();
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(proxy(HttpMode::Record, &ca, Some(&origin_ca.pem)), &hub).await;
    let authority = format!("localhost:{}", up.port());
    let (_stream, alpn) = tls(tunnel(addr, &authority).await, &ca.cert_pem).await;
    assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn an_h2_stream_over_the_limit_passes_on_unrecorded() {
    let (up, _server) = upstream(None).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(http_proxy(HttpMode::Record, None), &hub).await;
    let send = client(TcpStream::connect(addr).await.unwrap()).await;
    let body: Bytes = (0..BIG).map(|i| u8::try_from(i % 251).unwrap()).collect::<Vec<_>>().into();
    let got = call(&send, &format!("http://{up}/echo"), body.clone()).await;
    assert_eq!((got.status, got.body.len()), (200, BIG));
    assert!(got.body == body, "the app gets every byte");
    assert_eq!(hub.effects(), []);
    assert_eq!(hub.settled_open_calls().await, 0);
    let op = Attribution::Op(OpId::try_from("op7".to_owned()).unwrap());
    assert_eq!(*hub.lost_calls.lock().unwrap(), [op]);
    assert_eq!(stats.snapshot().fail_open, 1);
    // Replay cannot key a body over the limit, so it refuses the call and opens no socket.
    let (addr, stats) = start(http_proxy(HttpMode::Replay, None), &FakeHub::replaying(&hub)).await;
    let send = client(TcpStream::connect(addr).await.unwrap()).await;
    assert_eq!(call(&send, &format!("http://{up}/echo"), body).await.status, 413);
    assert_eq!(stats.snapshot().upstream_connects, 0);
}

#[tokio::test]
async fn a_bad_first_frame_is_relayed_raw_in_record_and_closed_in_replay() {
    // A DATA frame on stream 0 where the SETTINGS frame must be.
    let bad = [PREFACE, &[0, 0, 0, 0, 0, 0, 0, 0, 0], b"rest"].concat();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let expected = bad.len();
    let origin = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut got = vec![0; expected];
        tcp.read_exact(&mut got).await.unwrap();
        tcp.write_all(b"pong").await.unwrap();
        got
    });
    let ca = Ca::generate().unwrap();
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(proxy(HttpMode::Record, &ca, None), &hub).await;
    let mut tcp = tunnel(addr, &authority).await;
    tcp.write_all(&bad).await.unwrap();
    let mut pong = [0; 4];
    tcp.read_exact(&mut pong).await.unwrap();
    assert_eq!((&pong, origin.await.unwrap()), (b"pong", bad.clone()));
    assert_eq!(stats.snapshot().fail_open, 1);
    assert_eq!(hub.effects(), []);
    let (addr, stats) = start(proxy(HttpMode::Replay, &ca, None), &hub).await;
    let mut tcp = tunnel(addr, &authority).await;
    tcp.write_all(&bad).await.unwrap();
    let mut rest = Vec::new();
    let _ = tcp.read_to_end(&mut rest).await;
    assert_eq!(rest, b"", "replay closes with no reply");
    assert_eq!(stats.snapshot().upstream_connects, 0);
}

#[tokio::test]
async fn replay_offers_h2_except_to_a_trace_hop() {
    let ca = Ca::generate().unwrap();
    let hub = Arc::new(FakeHub::default());
    let (open, _) = start(proxy(HttpMode::Replay, &ca, None), &hub).await;
    let (_stream, alpn) = tls(tunnel(open, "localhost:8443").await, &ca.cert_pem).await;
    assert_eq!(alpn.as_deref(), Some(&b"h2"[..]));
    // A trace hop goes live to its replay app over HTTP/1.1, so it keeps HTTP/1.1.
    let route = Route {
        host: "localhost".to_owned(),
        port: 8443,
        addr: "127.0.0.1:9".parse().unwrap(),
        op: OpId::try_from("op9".to_owned()).unwrap(),
        trace: None,
    };
    let routed = HttpProxy { routes: Arc::new([route]), ..proxy(HttpMode::Replay, &ca, None) };
    let (addr, _) = start(routed, &hub).await;
    let (_stream, alpn) = tls(tunnel(addr, "localhost:8443").await, &ca.cert_pem).await;
    assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn a_reply_recorded_over_http1_replays_over_h2_with_its_header_bytes() {
    let url = "http://files.test/report";
    let call = Call::Http {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers: vec![],
        body: Body::from_bytes(b"q"),
    };
    // HTTP/1.1 allows bytes past ASCII in a value, and an HTTP/1.1 recording keeps them.
    let disposition = "attachment; filename=\"caf\u{e9}.txt\"";
    let headers = vec![
        ("Content-Disposition".to_owned(), disposition.to_owned()),
        ("content-length".to_owned(), "999".to_owned()),
    ];
    let reply =
        Reply::Http { status: 200, headers, body: Body::from_bytes(b"ok"), trailers: vec![] };
    let hub = Arc::new(FakeHub::default());
    hub.answer(&call, Replayed::Recorded(reply));
    let (addr, stats) = start(http_proxy(HttpMode::Replay, None), &hub).await;
    let send = client(TcpStream::connect(addr).await.unwrap()).await;
    let mut send = send.ready().await.unwrap();
    let (head, mut tx) = send.send_request(Request::post(url).body(()).unwrap(), false).unwrap();
    tx.send_data(Bytes::from_static(b"q"), true).unwrap();
    let (parts, mut rx) = head.await.unwrap().into_parts();
    assert_eq!((parts.status.as_u16(), read_body(&mut rx).await), (200, b"ok".to_vec()));
    assert_eq!(parts.headers["content-disposition"].as_bytes(), disposition.as_bytes());
    // The recorded length is dropped: redaction can change the body.
    assert!(!parts.headers.contains_key("content-length"));
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// A gRPC client reads the status from the trailers of an `--answer`, not from the HTTP status.
#[tokio::test]
async fn an_answer_with_trailers_replays_them_as_h2_trailers_for_grpc() {
    let base = "http://items.test";
    let cases = [
        (r#"{"status":200,"trailers":{"grpc-status":"0"}}"#, vec![("grpc-status", "0")]),
        (
            r#"{"status":200,"trailers":{"grpc-status":"5","grpc-message":"not found"}}"#,
            vec![("grpc-status", "5"), ("grpc-message", "not found")],
        ),
    ];
    let hub = Arc::new(FakeHub::default());
    for (i, (text, _)) in cases.iter().enumerate() {
        let url = format!("{base}/shop.Items/Get{i}");
        let call = Call::Http {
            method: "POST".to_owned(),
            url,
            headers: vec![],
            body: Body::from_bytes(&grpc_frame(b"")),
        };
        let json: serde_json::Value = serde_json::from_str(text).unwrap();
        let answer = Answer::parse(Protocol::Http, &json).unwrap();
        hub.answer(&call, Replayed::Answer(answer));
    }
    let (addr, stats) = start(http_proxy(HttpMode::Replay, None), &hub).await;
    let send = client(TcpStream::connect(addr).await.unwrap()).await;
    for (i, (_, expected)) in cases.iter().enumerate() {
        let got = call(&send, &format!("{base}/shop.Items/Get{i}"), grpc_frame(b"")).await;
        assert_eq!((got.status, got.body.len()), (200, 0));
        let mut seen: Vec<_> =
            got.trailers.iter().map(|(k, v)| (k.as_str(), v.to_str().unwrap())).collect();
        seen.sort_unstable();
        let mut expected = expected.clone();
        expected.sort_unstable();
        assert_eq!(seen, expected);
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);
}
