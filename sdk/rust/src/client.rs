use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout_at};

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

type Rx = oneshot::Receiver<Value>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

pub(crate) struct Conn {
    wr: OwnedWriteHalf,
    pending: Pending,
    alive: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct Client {
    pub addr: String,
    pub next_id: AtomicU64,
    pub conn: Mutex<Option<Conn>>,
}

impl Client {
    pub async fn request(self: &Arc<Self>, msg: Value, wait: Duration) -> Option<Value> {
        let at = Instant::now() + wait;
        let rx = self.deliver(msg, true, at).await??;
        timeout_at(at, rx).await.ok()?.ok()
    }

    pub async fn notify(self: &Arc<Self>, msg: Value, wait: Duration) {
        self.deliver(msg, false, Instant::now() + wait).await;
    }

    /// Runs [`Self::send`] in its own task. The app can drop an op at any await, for example with
    /// a timeout, and a dropped write would leave half a line on the connection of all ops.
    async fn deliver(self: &Arc<Self>, msg: Value, reply: bool, at: Instant) -> Option<Option<Rx>> {
        let client = Arc::clone(self);
        tokio::spawn(async move { client.send(msg, reply, at).await }).await.ok()?
    }

    async fn send(&self, mut msg: Value, reply: bool, at: Instant) -> Option<Option<Rx>> {
        let mut guard = self.conn.lock().await;
        if !guard.as_ref().is_some_and(|c| c.alive.load(SeqCst)) {
            *guard = timeout_at(at, self.connect()).await.ok()?;
        }
        let conn = guard.as_mut()?;
        let id = self.next_id.fetch_add(1, SeqCst);
        msg["id"] = id.into();
        // An unanswered entry stays until the engine answers late or the socket closes.
        let (tx, rx) = oneshot::channel();
        if reply {
            conn.pending.lock().await.insert(id, tx);
        }
        let mut line = format!("{msg}\n");
        if msg["t"] == "start" && line.len() > MAX_LINE {
            // The engine refuses the line. Its op must still open, or its calls go to other ops.
            let mut skip = skip_frame(msg["req"]["target"].as_str().unwrap_or_default(), TOO_LARGE);
            (skip["id"], skip["op"]) = (id.into(), msg["op"].take());
            line = format!("{skip}\n");
        }
        // A write that fails or stalls may leave half a line. Drop the socket so it never mixes.
        if !matches!(timeout_at(at, conn.wr.write_all(line.as_bytes())).await, Ok(Ok(()))) {
            *guard = None;
            return None;
        }
        Some(reply.then_some(rx))
    }

    async fn connect(&self) -> Option<Conn> {
        let stream = TcpStream::connect(&self.addr).await.ok()?;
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
                let tx = pending.lock().await.remove(&id);
                let _ = tx.map(|tx| tx.send(frame));
            }
            alive.store(false, SeqCst);
            pending.lock().await.clear();
        });
        let hello = json!({"id": self.next_id.fetch_add(1, SeqCst), "t": "hello", "sdk": "rust", "version": env!("CARGO_PKG_VERSION")});
        conn.wr.write_all(format!("{hello}\n").as_bytes()).await.ok()?;
        Some(conn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On Linux, a signal that ends the app loses each small `end` that the kernel still holds.
    #[tokio::test]
    async fn a_small_frame_is_not_held_back() {
        let engine = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = engine.local_addr().unwrap().to_string();
        let conn = Client { addr, ..Client::default() }.connect().await.unwrap();
        assert!(conn.wr.as_ref().nodelay().unwrap());
    }
}
