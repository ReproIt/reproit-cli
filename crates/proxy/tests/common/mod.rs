//! Shared test parts: a fake `Hub` that records into a Vec and replays from a map, a proxy
//! started on an ephemeral port, and a scripted upstream that checks the exact bytes it gets.

#![allow(dead_code)] // Each test binary uses a different part of this module.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{BasicConstraints, Certificate, CertificateParams, IsCa, Issuer, KeyPair};
use reproit_proxy::{Attribution, Ca, HttpMode, HttpProxy, Hub, Replayed, Stats, WireProxy, serve};
use reproit_record::{Call, CallKey, Effect, OpId, Protocol};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

#[derive(Default)]
pub struct FakeHub {
    pub recorded: Mutex<Vec<(Attribution, Effect, bool)>>,
    pub replies: Mutex<HashMap<CallKey, Replayed>>,
    /// Calls attributed to an op that have not ended yet, as the engine counts them. Negative
    /// means a call ended twice.
    open_calls: AtomicI64,
}

impl Hub for FakeHub {
    fn attribute(&self, _protocol: Protocol, tag: Option<&OpId>) -> Attribution {
        self.open_calls.fetch_add(i64::from(tag.is_some()), Ordering::SeqCst);
        tag.map_or(Attribution::Boot, |op| Attribution::Op(op.clone()))
    }

    fn record(&self, attribution: Attribution, effect: Effect, support: bool) {
        self.release(attribution.clone());
        self.recorded.lock().unwrap().push((attribution, effect, support));
    }

    fn release(&self, attribution: Attribution) {
        let op = matches!(attribution, Attribution::Op(_));
        self.open_calls.fetch_sub(i64::from(op), Ordering::SeqCst);
    }

    fn replay(&self, call: &Call) -> Option<Replayed> {
        self.replies.lock().unwrap().get(&call.key()).cloned()
    }
}

impl FakeHub {
    /// A replay hub that serves every effect another hub recorded.
    pub fn replaying(recorded: &FakeHub) -> Arc<Self> {
        Self::replaying_only(recorded, |_, _| true)
    }

    /// A replay hub with what the capture of `op` holds: the support calls and the calls of `op`.
    pub fn replaying_op(recorded: &FakeHub, op: &Attribution) -> Arc<Self> {
        Self::replaying_only(recorded, |attribution, support| support || attribution == op)
    }

    fn replaying_only(recorded: &FakeHub, keep: impl Fn(&Attribution, bool) -> bool) -> Arc<Self> {
        let hub = Self::default();
        for (attribution, effect, support) in recorded.recorded.lock().unwrap().iter() {
            if keep(attribution, *support) {
                let reply = Replayed::Recorded(effect.reply.clone());
                hub.replies.lock().unwrap().insert(effect.key.clone(), reply);
            }
        }
        Arc::new(hub)
    }

    pub fn answer(&self, call: &Call, replayed: Replayed) {
        self.replies.lock().unwrap().insert(call.key(), replayed);
    }

    pub fn effects(&self) -> Vec<(Attribution, Effect, bool)> {
        self.recorded.lock().unwrap().clone()
    }

    /// Waits up to 5 s for every attributed call to end, since a connection task ends its call
    /// after the client has its reply. Returns the open count then.
    pub async fn settled_open_calls(&self) -> i64 {
        for _ in 0..100 {
            if self.open_calls.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.open_calls.load(Ordering::SeqCst)
    }
}

/// Starts `proxy` on an ephemeral port.
pub async fn start<P: WireProxy, H: Hub>(proxy: P, hub: &Arc<H>) -> (SocketAddr, Arc<Stats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(Stats::default());
    let hub: Arc<dyn Hub> = Arc::clone(hub) as Arc<dyn Hub>;
    tokio::spawn(serve(listener, Arc::new(proxy), hub, Arc::clone(&stats)));
    (addr, stats)
}

/// An HTTP proxy with no routes and no upstream TLS, intercepting `CONNECT` when it has a `ca`.
pub fn http_proxy(mode: HttpMode, ca: Option<Ca>) -> HttpProxy {
    HttpProxy { mode, ca: ca.map(Arc::new), routes: Arc::new([]), upstream_tls: None }
}

/// An upstream for one connection. For each step it reads exactly as many bytes as expected,
/// then writes the reply. It returns what it read in each step and anything after the last.
pub async fn scripted(steps: Vec<(Vec<u8>, Vec<u8>)>) -> (String, JoinHandle<Vec<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        for (expect, reply) in steps {
            let mut buf = vec![0; expect.len()];
            socket.read_exact(&mut buf).await.unwrap();
            got.push(buf);
            socket.write_all(&reply).await.unwrap();
        }
        let mut rest = Vec::new();
        let _ = socket.read_to_end(&mut rest).await;
        got.push(rest);
        got
    });
    (addr, task)
}

/// Writes `send` and reads exactly `expect.len()` bytes back.
pub async fn exchange(stream: &mut TcpStream, send: &[u8], expect: &[u8]) -> Vec<u8> {
    stream.write_all(send).await.unwrap();
    let mut buf = vec![0; expect.len()];
    stream.read_exact(&mut buf).await.unwrap();
    buf
}

/// Reads one HTTP response with a Content-Length body.
pub async fn read_http<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        buf.push(byte[0]);
    }
    let head = String::from_utf8(buf.clone()).unwrap();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |len| len.trim().parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    buf.extend(body);
    String::from_utf8(buf).unwrap()
}

/// Sends `GET <url>` (absolute form, for the HTTP proxy) and returns the whole reply, which is
/// empty when the proxy closes the connection without one.
pub async fn get(proxy: impl tokio::net::ToSocketAddrs, url: &str) -> String {
    let mut client = TcpStream::connect(proxy).await.unwrap();
    let request = format!("GET {url} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut reply));
    // A reset after the close is a failed call too.
    let _ = read.await.expect("the proxy closes the connection");
    String::from_utf8_lossy(&reply).into_owned()
}

/// A throwaway CA, and a leaf certificate for one host that it signed.
pub struct TestCa {
    pub pem: String,
    pub leaf: Certificate,
    pub key: KeyPair,
}

impl TestCa {
    pub fn new(host: &str) -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let pem = params.self_signed(&ca_key).unwrap().pem();
        let issuer = Issuer::new(params, ca_key);
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec![host.to_owned()]).unwrap();
        Self { pem, leaf: leaf.signed_by(&key, &issuer).unwrap(), key }
    }

    /// A TLS server that presents the leaf.
    pub fn acceptor(&self) -> TlsAcceptor {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.serialize_der()));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.leaf.der().clone()], key)
            .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }
}
