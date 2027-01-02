//! The NDJSON control server that shims talk to. See `docs/protocol.md`, "Control frames".

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reproit_proxy::LateReset;
use reproit_record::{
    EngineFrame, EngineMsg, HttpRequest, Mode, OpId, Outcome, ShimFrame, ShimMsg, SkipReason,
    Ticks, TraceLink,
};
use serde::Deserialize;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// The longest line a shim may send.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// One connection per app process, so this bounds memory without limiting real apps.
const MAX_CONNECTIONS: usize = 256;
/// Open ops tracked per connection. The recorder holds at most this many ops in flight too.
const MAX_OPEN_OPS: usize = 10_000;

/// The work that [`Control::closed`] does after the connection is gone.
pub type Closing<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// What the control server asks of the engine in either mode.
pub trait Control: Send + Sync + 'static {
    fn mode(&self) -> Mode;
    /// `Ok` in record mode, `Ticks` in replay mode.
    fn start(&self, op: OpId, req: HttpRequest, link: TraceLink) -> EngineMsg;
    /// Opens an op that writes no capture. Replay refuses it: a recorded request always fits.
    fn skip(&self, _op: OpId, _target: &str, _reason: SkipReason) -> EngineMsg {
        EngineMsg::Error { message: "replay takes no skip".to_owned() }
    }
    fn end(&self, op: OpId, outcome: Outcome, ticks: Ticks) -> EngineMsg;
    /// True when a shim may run its next handlers before the engine has read their `start`.
    /// `held` says that this connection has that permission already.
    fn may_not_wait(&self, _held: bool) -> bool {
        false
    }
    /// The handler of `op`, which just started, did not wait. `held` is as above.
    fn did_not_wait(&self, _op: &OpId, _held: bool) {}
    /// A connection with the permission has ended, or its shim waits for each `start` again.
    fn waits_again(&self) {}
    /// True when one app process serves many captures. See `reproit_proxy::LateReset`.
    fn many_connections(&self) -> bool {
        false
    }
    /// The server could not read a frame and answered with an error. `ended` is the op of a
    /// refused `end`, which gets no other `end`.
    fn refused(&self, _ended: Option<OpId>, _why: &str) {}
    /// The shim connection closed with `open` ops started and not ended. A shim keeps its
    /// connection for the life of its process, so these requests ended with the process.
    /// Replay ignores this: the missing `end` already is its verdict. The control server awaits
    /// the result, so the engine can wait (bounded) for replies that are still on the wire.
    fn closed(&self, _open: Vec<OpId>) -> Closing<'_> {
        Box::pin(std::future::ready(()))
    }
}

/// Serves shims on `listener` until accepting fails for good. One task per connection.
/// Invalid frames get an `error` frame with the frame ID, or 0 when the ID is unreadable.
///
/// # Errors
/// Never in practice: accept errors such as too many open files are waited out.
pub async fn serve_control(
    listener: TcpListener,
    control: Arc<dyn Control>,
) -> std::io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Usually out of file descriptors: wait for some to close instead of spinning.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let control = Arc::clone(&control);
        tokio::spawn(async move {
            let closing = control.many_connections().then(|| LateReset::of(&stream));
            // A broken connection only ends this shim's session.
            let _ = serve_connection(stream, control.as_ref()).await;
            if let Some(closing) = closing {
                closing.finish().await;
            }
            drop(slot);
        });
    }
}

enum Line {
    Full,
    TooLong,
    Eof,
}

/// Reads one line into `buf` without the newline. A line over the limit is skipped to its end
/// so that memory stays bounded.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Line> {
    buf.clear();
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if buf.is_empty() && !too_long { Line::Eof } else { Line::Full });
        }
        let (part, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(at) => (&chunk[..at], Some(at + 1)),
            None => (chunk, None),
        };
        if !too_long && buf.len() + part.len() <= MAX_LINE_BYTES {
            buf.extend_from_slice(part);
        } else {
            too_long = true;
            buf.clear();
        }
        let used = done.unwrap_or(chunk.len());
        reader.consume(used);
        if done.is_some() {
            return Ok(if too_long { Line::TooLong } else { Line::Full });
        }
    }
}

/// What the server knows of one shim connection.
#[derive(Default)]
struct Shim {
    /// Ops that started and did not end.
    open: HashSet<OpId>,
    /// The engine allowed it to not wait, and it has not said that it waits again.
    no_wait: bool,
}

/// Serves one shim. On any close (EOF, reset, or read error) the ops still open on this
/// connection go to [`Control::closed`].
async fn serve_connection(stream: TcpStream, control: &dyn Control) -> std::io::Result<()> {
    let mut shim = Shim::default();
    let served = serve_lines(stream, control, &mut shim).await;
    control.closed(shim.open.into_iter().collect()).await;
    if shim.no_wait {
        control.waits_again();
    }
    served
}

async fn serve_lines(
    stream: TcpStream,
    control: &dyn Control,
    shim: &mut Shim,
) -> std::io::Result<()> {
    // The halves of `into_split` would shut the socket down when they drop, before `LateReset`.
    let (read, write) = tokio::io::split(stream);
    // An app that a signal ends reads no more replies, but the frames that it sent are still in
    // the socket. So a failed write ends the replies, and the reads go on to the end of the stream.
    let mut write = Some(write);
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    loop {
        let reply = match read_line(&mut reader, &mut buf).await? {
            Line::Eof => return Ok(()),
            Line::TooLong => {
                control.refused(None, "line is over 8 MiB");
                error_frame(0, "line is over 8 MiB")
            }
            Line::Full if buf.iter().all(u8::is_ascii_whitespace) => continue,
            Line::Full => handle_line(&buf, control, shim),
        };
        let mut out = serde_json::to_vec(&reply).unwrap_or_else(|_| b"{\"id\":0}".to_vec());
        out.push(b'\n');
        if let Some(to) = &mut write
            && to.write_all(&out).await.is_err()
        {
            write = None;
        }
    }
}

/// The reply to one line.
fn handle_line(line: &[u8], control: &dyn Control, shim: &mut Shim) -> EngineFrame {
    let frame: ShimFrame = match serde_json::from_slice(line) {
        Ok(frame) => frame,
        Err(err) => return refuse(line, control, &mut shim.open, &err.to_string()),
    };
    let msg = match frame.msg {
        ShimMsg::Hello { .. } => EngineMsg::Hello { mode: control.mode() },
        // A request line never holds a control byte, and a NUL could cut the path in a log.
        ShimMsg::Start { req, .. } if req.target.contains(|c: char| c.is_ascii_control()) => {
            let why = "start target has a control character";
            control.refused(None, why);
            return error_frame(frame.id, why);
        }
        ShimMsg::Start { op, req, no_wait, link } => {
            track(&mut shim.open, &op);
            if no_wait == Some(false) && std::mem::take(&mut shim.no_wait) {
                control.waits_again();
            }
            let mut reply = control.start(op.clone(), req, link);
            if no_wait == Some(true) {
                control.did_not_wait(&op, shim.no_wait);
            }
            if let EngineMsg::Ok { no_wait: allowed, .. } = &mut reply {
                *allowed = control.may_not_wait(shim.no_wait);
                shim.no_wait |= *allowed;
            }
            reply
        }
        ShimMsg::Skip { op, target, reason } => {
            track(&mut shim.open, &op);
            control.skip(op, &target, reason)
        }
        ShimMsg::End { op, outcome, ticks } => {
            shim.open.remove(&op);
            control.end(op, outcome, ticks)
        }
    };
    EngineFrame { id: frame.id, msg }
}

fn track(open: &mut HashSet<OpId>, op: &OpId) {
    if open.len() < MAX_OPEN_OPS {
        open.insert(op.clone());
    }
}

/// What the server can still read of a frame that it refuses. `serde_json` skips the other
/// fields without recursion, so this also reads a frame that is nested too deep.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Head {
    id: u64,
    t: String,
    op: Option<String>,
}

fn refuse(line: &[u8], control: &dyn Control, open: &mut HashSet<OpId>, why: &str) -> EngineFrame {
    let head: Head = serde_json::from_slice(line).unwrap_or_default();
    let ended = head.op.filter(|_| head.t == "end").and_then(|op| OpId::try_from(op).ok());
    if let Some(op) = &ended {
        open.remove(op);
    }
    control.refused(ended, why);
    error_frame(head.id, why)
}

fn error_frame(id: u64, message: &str) -> EngineFrame {
    EngineFrame { id, msg: EngineMsg::Error { message: message.to_owned() } }
}
