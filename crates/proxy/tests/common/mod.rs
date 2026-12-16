//! Shared test parts: a fake `Hub` that records into a Vec and replays from a map, a proxy
//! started on an ephemeral port, and a scripted upstream that checks the exact bytes it gets.

#![allow(dead_code)] // Each test binary uses a different part of this module.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use reproit_proxy::{Attribution, Hub, Replayed, Stats, WireProxy, serve};
use reproit_record::{Call, CallKey, Effect, OpId, Protocol};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Default)]
pub struct FakeHub {
    pub recorded: Mutex<Vec<(Attribution, Effect, bool)>>,
    pub replies: Mutex<HashMap<CallKey, Replayed>>,
}

impl Hub for FakeHub {
    fn attribute(&self, _protocol: Protocol, tag: Option<&OpId>) -> Attribution {
        tag.map_or(Attribution::Boot, |op| Attribution::Op(op.clone()))
    }

    fn record(&self, attribution: Attribution, effect: Effect, support: bool) {
        self.recorded.lock().unwrap().push((attribution, effect, support));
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
}

/// Starts `proxy` on an ephemeral port.
pub async fn start<P: WireProxy>(proxy: P, hub: &Arc<FakeHub>) -> (SocketAddr, Arc<Stats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(Stats::default());
    let hub: Arc<dyn Hub> = Arc::clone(hub) as Arc<dyn Hub>;
    tokio::spawn(serve(listener, Arc::new(proxy), hub, Arc::clone(&stats)));
    (addr, stats)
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
