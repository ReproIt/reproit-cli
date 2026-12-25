use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout_at};

use crate::breaker::{Breaker, Permit};
use crate::op::Mode;

/// The longest line that the engine reads.
const MAX_LINE: usize = 8 * 1024 * 1024;
/// The reasons of a `skip` frame.
pub(crate) const TOO_LARGE: &str = "too_large";
pub(crate) const UNREADABLE: &str = "unreadable";

/// The frame that opens an op for a request or job that cannot be recorded. The engine keeps its
/// calls out of the other ops in flight and writes no capture. [`crate::layer::begin`] adds `op`.
pub(crate) fn skip_frame(target: &str, reason: &str) -> Value {
    json!({"t": "skip", "target": target, "reason": reason})
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
/// A line that waits for its write. The writer takes it, or the caller that gives up does.
type Slot = Arc<Mutex<Option<String>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the caller waits for.
enum Ack {
    Reply(oneshot::Sender<Value>),
    Written(oneshot::Sender<()>),
}

struct Frame {
    id: u64,
    line: Slot,
    ack: Ack,
    /// A frame that opens an op can connect until this time. `None` is an `end`, which means
    /// nothing on a new connection, because the engine ends the ops of a closed one.
    connect_until: Option<Instant>,
}

/// Why a request has no reply.
pub(crate) enum NoReply {
    /// There is no connection.
    Gone,
    /// The engine missed the deadline. With `sent`, it can still read the frame later.
    Hung { sent: bool },
}

pub(crate) struct Client {
    addr: String,
    pub mode: Mode,
    breaker: Breaker,
    next_id: AtomicU64,
    /// The frames for [`write_frames`]. One queue keeps the order: an `end` never passes its
    /// `start`. It needs no limit, because only admitted ops add frames, a hung engine admits
    /// none, and a caller that gives up takes its line back.
    queue: Mutex<Option<mpsc::UnboundedSender<Frame>>>,
}

impl Client {
    pub fn new(addr: String, mode: Mode) -> Self {
        let (breaker, next_id, queue) = <(Breaker, AtomicU64, Mutex<_>)>::default();
        Self { addr, mode, breaker, next_id, queue }
    }

    /// Asks the circuit breaker. `None` means that the op must run without Repro It.
    pub fn admit(&self) -> Option<Permit<'_>> {
        self.breaker.admit()
    }

    /// Sends a frame and waits for its reply.
    pub async fn request(&self, msg: Value, wait: Duration) -> Result<Value, NoReply> {
        let at = Instant::now() + wait;
        let (tx, rx) = oneshot::channel();
        let connect_until = (msg["t"] != "end").then_some(at);
        let line = self.push(msg, Ack::Reply(tx), connect_until);
        match timeout_at(at, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) if Instant::now() < at => Err(NoReply::Gone),
            _ => Err(NoReply::Hung { sent: lock(&line).take().is_none() }),
        }
    }

    /// Queues an `end` and waits for its write, unless the engine hangs: then nobody waits.
    pub async fn end(&self, msg: Value, wait: Duration) {
        let written = self.end_later(msg);
        if self.breaker.is_closed()
            && tokio::time::timeout(wait, written).await.is_err()
            && self.mode == Mode::Record
        {
            self.breaker.trip();
        }
    }

    /// Queues an `end`. The result tells when it is written.
    pub fn end_later(&self, msg: Value) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.push(msg, Ack::Written(tx), None);
        rx
    }

    fn push(&self, mut msg: Value, ack: Ack, connect_until: Option<Instant>) -> Slot {
        // The `hello` of each connection has the ID 0.
        let id = self.next_id.fetch_add(1, SeqCst) + 1;
        msg["id"] = id.into();
        let mut text = format!("{msg}\n");
        if msg["t"] == "start" && text.len() > MAX_LINE {
            // The engine refuses the line. Its op must still open, or its calls go to other ops.
            let mut skip = skip_frame(msg["req"]["target"].as_str().unwrap_or_default(), TOO_LARGE);
            (skip["id"], skip["op"]) = (id.into(), msg["op"].take());
            text = format!("{skip}\n");
        }
        let line = Slot::new(Mutex::new(Some(text)));
        let frame = Frame { id, line: line.clone(), ack, connect_until };
        let mut queue = lock(&self.queue);
        let unsent = match queue.as_ref() {
            Some(tx) => tx.send(frame).err().map(|e| e.0),
            None => Some(frame),
        };
        // No writer runs yet, or its runtime is gone. Without a runtime the process is about to
        // end, which closes the connection.
        if let (Some(frame), Ok(runtime)) = (unsent, tokio::runtime::Handle::try_current()) {
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = tx.send(frame);
            runtime.spawn(write_frames(self.addr.clone(), rx));
            *queue = Some(tx);
        }
        line
    }
}

struct Conn {
    wr: OwnedWriteHalf,
    pending: Pending,
    alive: Arc<AtomicBool>,
}

/// Owns the connection and writes the queued frames in order. It is a task of its own, because
/// the app can drop an op at any await, and a dropped write would leave half a line on the
/// connection of all ops. A write has no deadline for the same reason: to give up would close the
/// connection, and the engine takes each op that is open at a close for a crash.
async fn write_frames(addr: String, mut queue: mpsc::UnboundedReceiver<Frame>) {
    let mut conn: Option<Conn> = None;
    while let Some(frame) = queue.recv().await {
        if !conn.as_ref().is_some_and(|c| c.alive.load(SeqCst)) {
            conn = match frame.connect_until {
                Some(at) => timeout_at(at, connect(&addr)).await.ok().flatten(),
                None => None,
            };
        }
        let Some(open) = &mut conn else { continue };
        // An empty slot is a caller that gave up.
        let Some(line) = lock(&frame.line).take() else { continue };
        let written = match frame.ack {
            Ack::Reply(tx) => {
                // An unanswered entry stays until the engine answers late or the socket closes.
                lock(&open.pending).insert(frame.id, tx);
                None
            }
            Ack::Written(tx) => Some(tx),
        };
        // The reader clears `pending` after it clears `alive`, so no entry can stay behind.
        let alive = open.alive.load(SeqCst);
        if !alive || open.wr.write_all(line.as_bytes()).await.is_err() {
            lock(&open.pending).clear();
            conn = None;
        } else if let Some(tx) = written {
            let _ = tx.send(());
        }
    }
}

async fn connect(addr: &str) -> Option<Conn> {
    let stream = TcpStream::connect(addr).await.ok()?;
    // Else the kernel can hold back a small `end` until the engine acknowledges the frame before
    // it, and a signal that ends the app meanwhile loses the `end`.
    stream.set_nodelay(true).ok()?;
    let (rd, wr) = stream.into_split();
    let mut conn = Conn { wr, pending: Pending::default(), alive: Arc::new(true.into()) };
    let (alive, pending) = (conn.alive.clone(), conn.pending.clone());
    tokio::spawn(async move {
        let mut reader = BufReader::new(rd).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
            let id = frame["id"].as_u64().unwrap_or(u64::MAX);
            let tx = lock(&pending).remove(&id);
            let _ = tx.map(|tx| tx.send(frame));
        }
        alive.store(false, SeqCst);
        lock(&pending).clear();
    });
    let hello = json!({"id": 0, "t": "hello", "sdk": "rust", "version": env!("CARGO_PKG_VERSION")});
    conn.wr.write_all(format!("{hello}\n").as_bytes()).await.ok()?;
    Some(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On Linux, a signal that ends the app loses each small `end` that the kernel still holds.
    #[tokio::test]
    async fn a_small_frame_is_not_held_back() {
        let engine = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = engine.local_addr().unwrap().to_string();
        let conn = connect(&addr).await.unwrap();
        assert!(conn.wr.as_ref().nodelay().unwrap());
    }
}
