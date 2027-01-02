use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
// Not the clock of tokio, which an app can pause, and the lease must still end.
use std::time::{Duration, Instant as Monotonic};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout_at};

use crate::breaker::{Breaker, Permit};
use crate::op::Mode;

/// The longest line that the engine reads.
const MAX_LINE: usize = 8 * 1024 * 1024;
/// How long one reply lets the next `start`s not wait. An engine that hangs is then found.
const LEASE: Duration = Duration::from_secs(1);
/// The longest `no_wait` field that [`Client::start`] adds to a line.
const NO_WAIT_ROOM: usize = r#","no_wait":false"#.len();
/// The reasons of a `skip` frame.
pub(crate) const TOO_LARGE: &str = "too_large";
pub(crate) const UNREADABLE: &str = "unreadable";

/// The frame that opens an op for a request or job that cannot be recorded. The engine keeps its
/// calls out of the other ops in flight and writes no capture. [`crate::layer::begin`] adds `op`.
pub(crate) fn skip_frame(target: &str, reason: &str) -> Value {
    json!({"t": "skip", "target": target, "reason": reason})
}

/// What the engine last said about handlers that do not wait, on the current connection.
#[derive(Clone, Copy, Default)]
enum NoWait {
    #[default]
    None,
    /// With the time of the last reply that allowed it.
    Allowed(Monotonic),
    TakenBack,
}

/// Who gets a reply.
enum Reply {
    Caller(oneshot::Sender<Value>),
    /// The handler did not wait. With the time at which the reply is late.
    Nobody(Monotonic),
}

struct Waiting {
    reply: Reply,
    start: bool,
}

/// What the client and the tasks of the current connection share.
#[derive(Default)]
struct Link {
    no_wait: NoWait,
    pending: HashMap<u64, Waiting>,
    /// The unwaited `start`s with the times at which their replies are late, oldest first.
    unwaited: VecDeque<(Monotonic, u64)>,
    /// A reply to an unwaited `start` came late.
    late: bool,
}

impl Link {
    fn answer(&mut self, frame: Value) {
        let id = frame["id"].as_u64().unwrap_or(u64::MAX);
        let Some(waiting) = self.pending.remove(&id) else { return };
        if waiting.start && frame["t"] == "ok" {
            if frame["no_wait"] == true {
                self.no_wait = NoWait::Allowed(Monotonic::now());
            } else if matches!(self.no_wait, NoWait::Allowed(_)) {
                self.no_wait = NoWait::TakenBack;
            }
        }
        match waiting.reply {
            Reply::Caller(tx) => {
                let _ = tx.send(frame);
            }
            Reply::Nobody(due) => self.late |= Monotonic::now() > due,
        }
    }

    /// Forgets each unwaited `start` whose reply is late, and says whether there was one.
    fn overdue(&mut self) -> bool {
        let mut overdue = std::mem::take(&mut self.late);
        let now = Monotonic::now();
        while let Some(&(due, id)) = self.unwaited.front()
            && due <= now
        {
            self.unwaited.pop_front();
            overdue |= self.pending.remove(&id).is_some();
        }
        overdue
    }
}

/// Ends a connection once. The next one starts with no permission and no replies due.
fn close(link: &Mutex<Link>, alive: &AtomicBool) {
    let mut link = lock(link);
    if alive.swap(false, SeqCst) {
        *link = Link::default();
    }
}

/// A line that waits for its write. The writer takes it, or the caller that gives up does.
type Slot = Arc<Mutex<Option<String>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the caller waits for.
enum Ack {
    Reply(Reply),
    Written(oneshot::Sender<()>),
}

/// A frame as text, before it is queued.
struct Encoded {
    id: u64,
    text: String,
    /// It is a `start`. Only its reply says something about waiting.
    start: bool,
}

struct Frame {
    id: u64,
    start: bool,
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
    /// Lock it before `queue`.
    link: Arc<Mutex<Link>>,
}

impl Client {
    pub fn new(addr: String, mode: Mode) -> Self {
        let (breaker, next_id, queue, link) = <(Breaker, AtomicU64, Mutex<_>, _)>::default();
        Self { addr, mode, breaker, next_id, queue, link }
    }

    /// Asks the circuit breaker. `None` means that the op must run without Repro It.
    pub fn admit(&self) -> Option<Permit<'_>> {
        // Nobody waits for an unwaited reply, so the next op looks whether one is late.
        if lock(&self.link).overdue() {
            self.breaker.trip();
        }
        self.breaker.admit()
    }

    /// Sends `msg`, a `start` or `skip` frame. `Ok(None)` means that the frame is queued and that
    /// the handler can run before the reply comes.
    pub async fn start(&self, msg: Value, wait: Duration) -> Result<Option<Value>, NoReply> {
        let mut frame = self.encode(msg);
        let at = Instant::now() + wait;
        let (line, rx) = {
            // The lock puts the frames on the queue in the order of the decisions, so no
            // `start` that says it does not wait follows one that says it waits.
            let link = lock(&self.link);
            let allowed = match link.no_wait {
                NoWait::Allowed(since) if frame.start => Some((true, since.elapsed() <= LEASE)),
                NoWait::TakenBack if frame.start => Some((false, false)),
                _ => None,
            };
            let mut at_once = false;
            if let Some((no_wait, fresh)) = allowed.filter(|_| self.mode == Mode::Record) {
                // The line ends with "}\n".
                frame.text.truncate(frame.text.len() - 2);
                let field = if no_wait { "true" } else { "false" };
                frame.text.extend([",\"no_wait\":", field, "}\n"]);
                at_once = fresh;
            }
            if at_once {
                let reply = Reply::Nobody(Monotonic::now() + wait);
                self.push(frame, Ack::Reply(reply), Some(at));
                return Ok(None);
            }
            let (tx, rx) = oneshot::channel();
            (self.push(frame, Ack::Reply(Reply::Caller(tx)), Some(at)), rx)
        };
        reply_by(at, &line, rx).await.map(Some)
    }

    /// Sends a frame and waits for its reply.
    pub async fn request(&self, msg: Value, wait: Duration) -> Result<Value, NoReply> {
        let at = Instant::now() + wait;
        let (tx, rx) = oneshot::channel();
        let connect_until = (msg["t"] != "end").then_some(at);
        let line = self.push(self.encode(msg), Ack::Reply(Reply::Caller(tx)), connect_until);
        reply_by(at, &line, rx).await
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
        self.push(self.encode(msg), Ack::Written(tx), None);
        rx
    }

    fn encode(&self, mut msg: Value) -> Encoded {
        // The `hello` of each connection has the ID 0.
        let id = self.next_id.fetch_add(1, SeqCst) + 1;
        msg["id"] = id.into();
        let mut text = format!("{msg}\n");
        let mut start = msg["t"] == "start";
        if start && text.len() + NO_WAIT_ROOM > MAX_LINE {
            // The engine refuses the line. Its op must still open, or its calls go to other ops.
            let mut skip = skip_frame(msg["req"]["target"].as_str().unwrap_or_default(), TOO_LARGE);
            (skip["id"], skip["op"]) = (id.into(), msg["op"].take());
            (text, start) = (format!("{skip}\n"), false);
        }
        Encoded { id, text, start }
    }

    fn push(&self, frame: Encoded, ack: Ack, connect_until: Option<Instant>) -> Slot {
        let Encoded { id, text, start } = frame;
        let line = Slot::new(Mutex::new(Some(text)));
        let frame = Frame { id, start, line: line.clone(), ack, connect_until };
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
            runtime.spawn(write_frames(self.addr.clone(), rx, self.link.clone()));
            *queue = Some(tx);
        }
        line
    }
}

async fn reply_by(
    at: Instant,
    line: &Slot,
    rx: oneshot::Receiver<Value>,
) -> Result<Value, NoReply> {
    match timeout_at(at, rx).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) if Instant::now() < at => Err(NoReply::Gone),
        _ => Err(NoReply::Hung { sent: lock(line).take().is_none() }),
    }
}

struct Conn {
    wr: OwnedWriteHalf,
    alive: Arc<AtomicBool>,
}

/// Owns the connection and writes the queued frames in order. It is a task of its own, because
/// the app can drop an op at any await, and a dropped write would leave half a line on the
/// connection of all ops. A write has no deadline for the same reason: to give up would close the
/// connection, and the engine takes each op that is open at a close for a crash.
async fn write_frames(
    addr: String,
    mut queue: mpsc::UnboundedReceiver<Frame>,
    shared: Arc<Mutex<Link>>,
) {
    let mut conn: Option<Conn> = None;
    while let Some(frame) = queue.recv().await {
        if !conn.as_ref().is_some_and(|c| c.alive.load(SeqCst)) {
            conn = match frame.connect_until {
                Some(at) => timeout_at(at, connect(&addr, shared.clone())).await.ok().flatten(),
                None => None,
            };
        }
        let Some(open) = &mut conn else { continue };
        // An empty slot is a caller that gave up.
        let Some(text) = lock(&frame.line).take() else { continue };
        let mut written = None;
        match frame.ack {
            Ack::Reply(reply) => {
                let mut link = lock(&shared);
                // A closed connection has no replies due, and the drop tells the caller.
                if open.alive.load(SeqCst) {
                    if let Reply::Nobody(due) = reply {
                        link.unwaited.push_back((due, frame.id));
                    }
                    // An unanswered entry stays until the engine answers late or the socket
                    // closes, and an unwaited one until it is late.
                    link.pending.insert(frame.id, Waiting { reply, start: frame.start });
                }
            }
            Ack::Written(tx) => written = Some(tx),
        }
        if !open.alive.load(SeqCst) || open.wr.write_all(text.as_bytes()).await.is_err() {
            close(&shared, &open.alive);
            conn = None;
        } else if let Some(tx) = written {
            let _ = tx.send(());
        }
    }
}

async fn connect(addr: &str, shared: Arc<Mutex<Link>>) -> Option<Conn> {
    let stream = TcpStream::connect(addr).await.ok()?;
    // Else the kernel can hold back a small `end` until the engine acknowledges the frame before
    // it, and a signal that ends the app meanwhile loses the `end`.
    stream.set_nodelay(true).ok()?;
    let (rd, wr) = stream.into_split();
    let mut conn = Conn { wr, alive: Arc::new(true.into()) };
    let alive = conn.alive.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(rd).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
            let mut link = lock(&shared);
            if alive.load(SeqCst) {
                link.answer(frame);
            }
        }
        close(&shared, &alive);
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
        let conn = connect(&addr, Arc::default()).await.unwrap();
        assert!(conn.wr.as_ref().nodelay().unwrap());
    }
}
