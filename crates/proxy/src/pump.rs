//! The frame loop that every proxy direction shares, the fail-open switch, and the FIFO that
//! pairs each recorded call with its reply.
//!
//! A direction is a sync state machine: it gets the unread bytes, takes one complete frame, and
//! writes what to send on. All parsing stays sync and testable, and all socket work is here.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reproit_record::{Call, Effect, OpId, Protocol, Reply};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::{Attribution, Hub, Io, MAX_FRAME_BYTES, Parsed, ProxyError, Stats, lock};

/// Pending calls on one connection. A client that pipelines more than this without reading
/// replies is relayed without recording.
const MAX_PENDING: usize = 4096;

/// Room for a frame header on top of the frame limit, before a buffer counts as too large.
const BUFFER_SLACK: usize = 64 * 1024;

pub(crate) const READ_CHUNK: usize = 16 * 1024;

/// Process-wide: the CLI sets it once at load, and passing it through every loop costs more.
static IDLE_MS: AtomicU64 = AtomicU64::new(300_000);

pub fn set_idle_timeout_ms(ms: u64) {
    IDLE_MS.store(ms, Ordering::Relaxed);
}

/// `[record] upstream_timeout_secs`, set like the idle time.
static UPSTREAM_MS: AtomicU64 = AtomicU64::new(30_000);

pub fn set_upstream_timeout_ms(ms: u64) {
    UPSTREAM_MS.store(ms, Ordering::Relaxed);
}

/// Bounds an HTTP wait on the upstream (connect, send, response head), so that a server that
/// accepts and never answers costs the app one error response, not a stalled call.
pub(crate) async fn within<T>(
    work: impl Future<Output = Result<T, ProxyError>>,
) -> Result<T, ProxyError> {
    tokio::time::timeout(upstream_timeout(), work).await.map_err(|_| ProxyError::Timeout)?
}

pub(crate) fn upstream_timeout() -> Duration {
    Duration::from_millis(UPSTREAM_MS.load(Ordering::Relaxed))
}

/// The time a connection may go without a byte, `[proxy] idle_timeout_secs`.
pub(crate) fn idle() -> Duration {
    Duration::from_millis(IDLE_MS.load(Ordering::Relaxed))
}

/// Shared by both directions of a connection, which closes after one to two idle times without a
/// byte. `read` then reports `Ok(0)`, as at end of stream.
#[derive(Default)]
pub(crate) struct Activity(AtomicBool);

impl Activity {
    pub(crate) async fn read<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> std::io::Result<usize> {
        self.watch(reader.read_buf(buf)).await.unwrap_or(Ok(0))
    }

    /// Waits for `work`, or gives up with `None` after one to two idle times in which nothing
    /// that shares this clock made progress.
    pub(crate) async fn watch<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let (idle, mut work) = (idle(), std::pin::pin!(work));
        loop {
            if let Ok(done) = tokio::time::timeout(idle, &mut work).await {
                self.0.store(true, Ordering::Relaxed);
                return Some(done);
            }
            if !self.0.swap(false, Ordering::Relaxed) {
                return None;
            }
        }
    }
}

pub(crate) enum Step {
    /// One frame was handled. The value is how many bytes it used.
    Consumed(usize),
    /// The bytes do not yet hold a complete frame.
    More,
    /// End the connection after the output is written.
    Close,
    /// An injected fault: write the output, wait `after_ms`, then close with no reply.
    Hangup { after_ms: u64 },
}

pub(crate) trait Direction: Send {
    /// Handles the first frame of `buf` and appends to `out` what to send on. In record mode a
    /// direction must not append anything when it returns an error, because the pump then
    /// relays the unconsumed bytes unchanged.
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError>;

    /// False while the direction still owes the client replies that the proxy made itself. A
    /// failed gate then waits, so that those replies keep their place before the raw relay.
    fn settled(&self) -> bool {
        true
    }
}

enum Stop {
    Close,
    Hangup(u64),
    Fail(&'static str),
}

/// Why a codec gave up, for the warning. It holds no payload bytes.
pub(crate) fn reason(err: &ProxyError) -> &'static str {
    match err {
        ProxyError::Malformed(why) | ProxyError::Unsupported(why) => why,
        ProxyError::TooLarge { .. } => "a frame over the size limit",
        _ => "an error",
    }
}

/// Moves frames from `reader` to `writer` through `dir` until end of stream. `relay` is the
/// record-mode recorder, and true for the direction that reads from the app: with it, a failed
/// step relays the rest unchanged (fail open). Without it
/// (replay), a failed step closes the connection after the output so far (fail closed).
pub(crate) async fn pump<R, W, D>(
    mut reader: R,
    mut writer: W,
    mut buf: Vec<u8>,
    dir: &mut D,
    relay: Option<(&Recorder, bool)>,
    shared: Option<&Activity>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    D: Direction,
{
    let own = Activity::default();
    let act = shared.unwrap_or(&own);
    let mut out = Vec::new();
    loop {
        let (pos, stop) = run_steps(&buf, &mut out, dir, relay.map(|(rec, _)| rec));
        writer.write_all(&out).await?;
        // TLS can keep the end of a large write in its own buffer until a flush.
        writer.flush().await?;
        out.clear();
        buf.drain(..pos);
        let stop = match stop {
            None if buf.len() > MAX_FRAME_BYTES + BUFFER_SLACK => {
                Some(Stop::Fail("a frame over the size limit"))
            }
            other => other,
        };
        if let Some(Stop::Hangup(after_ms)) = stop {
            tokio::time::sleep(std::time::Duration::from_millis(after_ms)).await;
        }
        match (stop, relay) {
            (None, _) => {}
            (Some(Stop::Fail(why)), Some((rec, from_app))) => {
                rec.stop(why);
                return raw_relay(&buf, reader, writer, act, from_app.then_some(rec)).await;
            }
            (Some(_), _) => return writer.shutdown().await,
        }
        buf.reserve(READ_CHUNK);
        if act.read(&mut reader, &mut buf).await? == 0 {
            if relay.is_some() {
                // Pass on a partial frame too: record mode never drops client bytes.
                writer.write_all(&buf).await?;
            }
            return writer.shutdown().await;
        }
    }
}

/// Serves a replay connection: the proxy is the server, so there is no upstream and no gate.
pub(crate) async fn pump_replay(
    client: TcpStream,
    dir: &mut impl Direction,
) -> std::io::Result<()> {
    let (reader, writer) = client.into_split();
    pump(reader, writer, Vec::new(), dir, None, None).await
}

/// Runs both pumps of a recorded connection. They share the fail-open switch of `rec`.
pub(crate) async fn pump_both(
    client: TcpStream,
    server: impl Io,
    bufs: (Vec<u8>, Vec<u8>),
    dirs: (&mut impl Direction, &mut impl Direction),
    rec: &Recorder,
) -> std::io::Result<()> {
    pump_halves(client.into_split(), server, bufs, dirs, rec).await
}

/// `pump_both` for a client that is not a plain socket.
pub(crate) async fn pump_halves(
    (client_read, client_write): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    server: impl Io,
    (cbuf, sbuf): (Vec<u8>, Vec<u8>),
    (up, down): (&mut impl Direction, &mut impl Direction),
    rec: &Recorder,
) -> std::io::Result<()> {
    let (server_read, server_write) = tokio::io::split(server);
    let act = Activity::default();
    let (a, b) = tokio::join!(
        pump(client_read, server_write, cbuf, up, Some((rec, true)), Some(&act)),
        pump(server_read, client_write, sbuf, down, Some((rec, false)), Some(&act)),
    );
    a.and(b)
}

fn run_steps<D: Direction>(
    buf: &[u8],
    out: &mut Vec<u8>,
    dir: &mut D,
    rec: Option<&Recorder>,
) -> (usize, Option<Stop>) {
    let mut pos = 0;
    while pos < buf.len() {
        if rec.is_some_and(Recorder::is_stopped) && dir.settled() {
            return (pos, Some(Stop::Fail("the other direction stopped")));
        }
        match dir.step(&buf[pos..], out) {
            Ok(Step::Consumed(n)) => pos += n,
            Ok(Step::More) => return (pos, None),
            Ok(Step::Close) => return (pos, Some(Stop::Close)),
            Ok(Step::Hangup { after_ms }) => return (pos, Some(Stop::Hangup(after_ms))),
            Err(err) => return (pos, Some(Stop::Fail(reason(&err)))),
        }
    }
    (pos, None)
}

/// Writes `pending`, then copies the rest of the stream unchanged, until the idle time ends it.
/// `lose` is set for the app's side of a connection that stopped recording: what the app sends
/// there can be a call that an op in flight then misses.
pub(crate) async fn raw_relay<R, W>(
    pending: &[u8],
    mut reader: R,
    mut writer: W,
    act: &Activity,
    lose: Option<&Recorder>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let report = |sent: &[u8]| {
        if let Some(rec) = lose.filter(|_| !sent.is_empty()) {
            rec.hub.lost();
        }
    };
    report(pending);
    writer.write_all(pending).await?;
    writer.flush().await?;
    // An empty buffer grows to 64 bytes and stays there, and each read then moves only that.
    let mut buf = Vec::with_capacity(READ_CHUNK);
    while act.read(&mut reader, &mut buf).await? > 0 {
        report(&buf);
        writer.write_all(&buf).await?;
        writer.flush().await?;
        buf.clear();
    }
    writer.shutdown().await
}

/// Copies both ways between two sockets until both sides end or sit idle. `a` is the app's
/// side, and `lose` is as for `raw_relay`.
pub(crate) async fn relay_pair(
    a: impl Io,
    b: impl Io,
    lose: Option<&Recorder>,
) -> std::io::Result<()> {
    let (act, (ar, aw), (br, bw)) = (Activity::default(), tokio::io::split(a), tokio::io::split(b));
    let (up, down) = (raw_relay(&[], ar, bw, &act, lose), raw_relay(&[], br, aw, &act, None));
    tokio::try_join!(up, down).map(drop)
}

/// Reads until `parse` finds a complete frame, then removes the frame bytes from `buf`.
/// `Ok(None)` is a clean end of stream. On error `buf` still holds the unparsed bytes.
pub(crate) async fn read_frame<R, T>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    parse: impl Fn(&[u8]) -> Parsed<T>,
) -> Result<Option<T>, ProxyError>
where
    R: AsyncRead + Unpin,
{
    loop {
        if let Some((frame, used)) = parse(buf)? {
            buf.drain(..used);
            return Ok(Some(frame));
        }
        if buf.len() > MAX_FRAME_BYTES + BUFFER_SLACK {
            return Err(ProxyError::TooLarge { size: buf.len() });
        }
        buf.reserve(READ_CHUNK);
        if Activity::default().read(reader, buf).await? == 0 {
            return Ok(None);
        }
    }
}

enum Pending {
    /// A call that waits for its reply. An entry with no call pairs a reply that is not
    /// recorded, so that the replies after it still find their calls.
    Call { call: Option<(Call, Attribution)>, support: bool },
    /// A reply that the proxy makes itself. It goes to the client in queue order.
    Local(Vec<u8>),
}

/// The record side of one connection: attribution, the FIFO of calls that wait for a reply,
/// and the fail-open switch.
pub(crate) struct Recorder {
    protocol: Protocol,
    hub: Arc<dyn Hub>,
    pub(crate) stats: Arc<Stats>,
    /// The one-way switch from recording to raw relay, shared by both directions.
    stopped: AtomicBool,
    queue: Mutex<VecDeque<Pending>>,
}

impl Recorder {
    pub(crate) fn new(protocol: Protocol, hub: Arc<dyn Hub>, stats: Arc<Stats>) -> Self {
        let queue = Mutex::new(VecDeque::new());
        Self { protocol, hub, stats, stopped: AtomicBool::new(false), queue }
    }

    /// Stops recording this connection for good. The first time, it warns and tells the hub
    /// that the ops in flight can miss calls.
    pub(crate) fn stop(&self, why: &str) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.stats.add_fail_open();
            self.stats.warn_stopped(self.protocol, why);
            self.hub.lost();
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// A call is complete on the client side. It is attributed now, while its operation is
    /// still in flight, and waits for its reply.
    pub(crate) fn push(
        &self,
        call: Option<Call>,
        tag: Option<&OpId>,
        support: bool,
    ) -> Result<(), ProxyError> {
        let call = call.map(|call| (call, self.attribute(tag, support)));
        self.enqueue(Pending::Call { call, support })
    }

    /// A reply that the proxy makes itself goes to the client after the replies of the calls
    /// before it, so a pipelining client still gets its replies in order.
    pub(crate) fn push_local(&self, reply: Vec<u8>) -> Result<(), ProxyError> {
        self.enqueue(Pending::Local(reply))
    }

    fn enqueue(&self, pending: Pending) -> Result<(), ProxyError> {
        let mut queue = lock(&self.queue);
        if queue.len() >= MAX_PENDING {
            return Err(ProxyError::Unsupported("too many pipelined calls"));
        }
        queue.push_back(pending);
        Ok(())
    }

    /// Appends the local replies at the front of the queue to `out`.
    pub(crate) fn take_local(&self, out: &mut Vec<u8>) {
        let mut queue = lock(&self.queue);
        while let Some(Pending::Local(_)) = queue.front() {
            if let Some(Pending::Local(reply)) = queue.pop_front() {
                out.extend_from_slice(&reply);
            }
        }
    }

    pub(crate) fn has_local(&self) -> bool {
        let queue = lock(&self.queue);
        queue.iter().any(|pending| matches!(pending, Pending::Local(_)))
    }

    /// False when `op` has ended.
    pub(crate) fn is_open(&self, op: &OpId) -> bool {
        self.hub.is_open(op)
    }

    /// Where a call that starts now goes. Support calls never make concurrent ops ambiguous.
    pub(crate) fn attribute(&self, tag: Option<&OpId>, support: bool) -> Attribution {
        if support { Attribution::Dropped } else { self.hub.attribute(self.protocol, tag) }
    }

    /// The reply to the oldest pending call is complete.
    pub(crate) fn finish(&self, reply: Reply) -> Result<(), ProxyError> {
        self.finish_with(|_| reply)
    }

    /// `finish` with a reply that depends on its call, for example to mask a password in it.
    pub(crate) fn finish_with(&self, reply: impl FnOnce(&Call) -> Reply) -> Result<(), ProxyError> {
        let pending = lock(&self.queue).pop_front();
        let Some(Pending::Call { call, support }) = pending else {
            return Err(ProxyError::Unsupported("a reply with no pending call"));
        };
        if let Some((call, attribution)) = call {
            let reply = reply(&call);
            self.record(attribution, call, reply, support);
        }
        Ok(())
    }

    /// The reply to the oldest pending call is not recorded: the app cancelled the call.
    pub(crate) fn discard(&self) {
        let pending = lock(&self.queue).pop_front();
        if let Some(Pending::Call { call: Some((_, attribution)), .. }) = pending {
            self.hub.release(attribution);
        }
    }

    /// Ends every pending call without a reply. The connection is over or relayed raw, so the
    /// hub must not wait for them.
    pub(crate) fn release_pending(&self) {
        let queue = std::mem::take(&mut *lock(&self.queue));
        for pending in queue {
            if let Pending::Call { call: Some((_, attribution)), .. } = pending {
                self.hub.release(attribution);
            }
        }
    }

    /// A call from `attribute` ended with no reply to record, for example a broker publish that
    /// was still waiting for its confirm when the connection closed.
    pub(crate) fn release(&self, attribution: Attribution) {
        self.hub.release(attribution);
    }

    pub(crate) fn record(&self, attribution: Attribution, call: Call, reply: Reply, support: bool) {
        self.stats.add_call();
        self.hub.record(attribution, Effect::new(call, reply), support);
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::{Activity, AsyncRead, raw_relay};

    /// Fills each buffer it gets from `left` bytes and counts the reads.
    struct Counted {
        left: usize,
        reads: usize,
    }

    impl AsyncRead for Counted {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let n = buf.remaining().min(self.left);
            buf.put_slice(&vec![7; n]);
            self.left -= n;
            self.reads += 1;
            Poll::Ready(Ok(()))
        }
    }

    /// An empty buffer gets room before the first read. Else each read moves only 64 bytes and a
    /// 64 MiB `COPY` takes seconds.
    #[tokio::test]
    async fn a_raw_relay_reads_in_large_chunks() {
        let mut reader = Counted { left: 1 << 20, reads: 0 };
        let mut out = Vec::new();
        raw_relay(b"x", &mut reader, &mut out, &Activity::default(), None).await.unwrap();
        assert_eq!(out.len(), (1 << 20) + 1);
        assert!(reader.reads <= 65, "{} reads for 1 MiB", reader.reads);
    }
}
