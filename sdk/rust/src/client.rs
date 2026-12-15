use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout_at};

type Rx = oneshot::Receiver<Value>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

struct Conn {
    wr: OwnedWriteHalf,
    pending: Pending,
    alive: Arc<AtomicBool>,
}

pub(crate) struct Client {
    addr: String,
    next_id: AtomicU64,
    conn: Mutex<Option<Conn>>,
}

impl Client {
    pub fn new(addr: String) -> Self {
        Self { addr, next_id: AtomicU64::new(1), conn: Mutex::new(None) }
    }

    pub async fn request(&self, msg: Value, wait: Duration) -> Option<Value> {
        let at = Instant::now() + wait;
        let rx = self.send(msg, true, at).await??;
        timeout_at(at, rx).await.ok()?.ok()
    }

    pub async fn notify(&self, msg: Value, wait: Duration) {
        self.send(msg, false, Instant::now() + wait).await;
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
        let line = format!("{msg}\n");
        // A write that fails or stalls may leave half a line. Drop the socket so it never mixes.
        if !matches!(timeout_at(at, conn.wr.write_all(line.as_bytes())).await, Ok(Ok(()))) {
            *guard = None;
            return None;
        }
        Some(reply.then_some(rx))
    }

    async fn connect(&self) -> Option<Conn> {
        let (rd, wr) = TcpStream::connect(&self.addr).await.ok()?.into_split();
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
        // The hello reply carries nothing the shim needs, and the reader drops it.
        let hello =
            json!({"id": 0, "t": "hello", "sdk": "rust", "version": env!("CARGO_PKG_VERSION")});
        conn.wr.write_all(format!("{hello}\n").as_bytes()).await.ok()?;
        Some(conn)
    }
}
