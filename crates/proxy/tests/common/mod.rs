//! Shared test parts: a fake `Hub` that records into a Vec and replays from a map, a proxy
//! started on an ephemeral port, a scripted upstream that checks the exact bytes it gets, client
//! message builders, and Docker containers for the live database tests.

#![allow(dead_code)] // Each test binary uses a different part of this module.

pub mod kafka;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{BasicConstraints, Certificate, CertificateParams, IsCa, Issuer, KeyPair};
use reproit_proxy::{
    Attribution, Ca, HttpMode, HttpProxy, Hub, Replayed, Stats, WireProxy, encode_msg, serve,
};
use reproit_record::{Body, Call, CallKey, Effect, OpId, PgStep, Protocol};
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
    /// Times a proxy said that it could not record every call.
    pub lost: AtomicI64,
    /// The calls that a proxy ended as happened but not recorded.
    pub lost_calls: Mutex<Vec<Attribution>>,
    /// The ops that `is_open` reports as in flight.
    pub open: Mutex<HashSet<OpId>>,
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

    fn release_lost(&self, attribution: Attribution) {
        self.lost_calls.lock().unwrap().push(attribution.clone());
        self.release(attribution);
    }

    fn lost(&self) {
        self.lost.fetch_add(1, Ordering::SeqCst);
    }

    fn is_open(&self, op: &OpId) -> bool {
        self.open.lock().unwrap().contains(op)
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

/// A hub with two operations in flight: a call without a tag cannot belong to either.
#[derive(Default)]
pub struct TwoOps {
    pub hub: FakeHub,
    pub ambiguous: AtomicU32,
}

impl Hub for TwoOps {
    fn attribute(&self, protocol: Protocol, tag: Option<&OpId>) -> Attribution {
        if tag.is_some() {
            return self.hub.attribute(protocol, tag);
        }
        self.ambiguous.fetch_add(1, Ordering::SeqCst);
        Attribution::Dropped
    }

    fn record(&self, attribution: Attribution, effect: Effect, support: bool) {
        self.hub.record(attribution, effect, support);
    }

    fn replay(&self, call: &Call) -> Option<Replayed> {
        self.hub.replay(call)
    }
}

/// One step of a Postgres round trip that runs a statement.
pub fn pg_step(sql: &str, params: Vec<Option<Body>>, execute: bool) -> PgStep {
    PgStep { sql: sql.to_owned(), params, execute, ..PgStep::default() }
}

/// Starts `proxy` on an ephemeral port.
pub async fn start<P: WireProxy, H: Hub>(proxy: P, hub: &Arc<H>) -> (SocketAddr, Arc<Stats>) {
    start_with(proxy, hub, Stats::default()).await
}

pub async fn start_with<P: WireProxy, H: Hub>(
    proxy: P,
    hub: &Arc<H>,
    stats: Stats,
) -> (SocketAddr, Arc<Stats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(stats);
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
        self.acceptor_alpn(&[])
    }

    /// A TLS server that presents the leaf and offers the ALPN protocols `alpn`.
    pub fn acceptor_alpn(&self, alpn: &[&[u8]]) -> TlsAcceptor {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.serialize_der()));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.leaf.der().clone()], key)
            .unwrap();
        config.alpn_protocols = alpn.iter().map(|name| name.to_vec()).collect();
        TlsAcceptor::from(Arc::new(config))
    }
}

/// Encodes a Redis command as an array of bulk strings, as clients send it.
pub fn encode_command(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A Postgres startup-phase packet: its length, `code`, then `extra`.
pub fn pg_startup(code: u32, extra: &[u8]) -> Vec<u8> {
    let len = u32::try_from(8 + extra.len()).unwrap();
    [&len.to_be_bytes()[..], &code.to_be_bytes(), extra].concat()
}

/// The protocol 3.0 `StartupMessage` of user `app` for database `shop`.
pub fn pg_startup_message() -> Vec<u8> {
    pg_startup(196_608, b"user\0app\0database\0shop\0\0")
}

/// `Parse` of `sql` as statement `name`, with no declared parameter types.
pub fn pg_parse(name: &str, sql: &str) -> Vec<u8> {
    encode_msg(b'P', format!("{name}\0{sql}\0\0\0").as_bytes())
}

/// `Bind` of `statement` to the unnamed portal with text parameters, and one result format
/// code (0 text, 1 binary) for each entry of `results`.
pub fn pg_bind(statement: &str, params: &[Option<&str>], results: &[u16]) -> Vec<u8> {
    let mut body = format!("\0{statement}\0").into_bytes();
    body.extend([0, 0]);
    body.extend(u16::try_from(params.len()).unwrap().to_be_bytes());
    for param in params {
        match param {
            Some(text) => {
                body.extend(u32::try_from(text.len()).unwrap().to_be_bytes());
                body.extend(text.as_bytes());
            }
            None => body.extend((-1i32).to_be_bytes()),
        }
    }
    body.extend(u16::try_from(results.len()).unwrap().to_be_bytes());
    body.extend(results.iter().flat_map(|code| code.to_be_bytes()));
    encode_msg(b'B', &body)
}

/// True when Docker runs. Without it the test prints that it skipped, except in CI (`CI` is
/// set), where Docker is part of the Linux job, so a missing Docker fails there.
pub fn docker_available(test: &str) -> bool {
    let info = Command::new("docker").args(["info", "--format", "{{.ServerVersion}}"]).output();
    if info.is_ok_and(|out| out.status.success()) {
        return true;
    }
    assert!(std::env::var_os("CI").is_none(), "{test}: Docker is required in CI");
    eprintln!("SKIPPED {test}: Docker is not available");
    false
}

/// Runs `docker` with `args` and returns its trimmed stdout.
pub fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("docker must be installed");
    assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A container with one port published on a loopback port that Docker picks. It stops, and so
/// is removed, when it drops, also when the test panics.
pub struct Container {
    pub id: String,
    pub addr: String,
}

impl Container {
    /// `docker run` with `args`: any run options, then the image and its arguments.
    pub fn run(port: u16, args: &[&str]) -> Self {
        let publish = format!("127.0.0.1::{port}");
        let id = docker(&[&["run", "-d", "--rm", "-p", &publish][..], args].concat());
        let mut container = Self { id, addr: String::new() };
        container.addr = docker(&["port", &container.id, &format!("{port}/tcp")]);
        container
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["stop", "-t", "1", &self.id]).output();
    }
}
