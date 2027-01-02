//! The Postgres proxy and its record mode. Record relays startup and authentication unchanged
//! (SCRAM works through a transparent relay), then runs two pumps: the client side cuts round
//! trips and removes SQL tags, the server side cuts replies at `ReadyForQuery`. Messages that the
//! client flushes and waits on before Sync (an asyncpg prepare, a cursor's Execute with a row
//! limit) are a round trip of their own, and its reply ends with the reply to its last message.
//! An app that turns TLS on in code gets TLS on loopback too, from the interception CA.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call, Protocol, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::activity::within;
use crate::pg_codec::{FrontendMsg, PgFrame, Startup, encode_msg, parse_frontend, pg_frame};
use crate::pg_codec::{error_response, startup_frame};
use crate::pg_columns::{Sent, completes, undescribed};
use crate::pg_trip::Trip;
use crate::pump::{Direction, Recorder, Step, pump_halves, read_frame, reason, relay_pair};
use crate::{
    Attribution, Hub, Io, LoopbackTls, Mode, ProxyError, Stats, UpstreamTls, WireProxy, check_size,
    connect_upstream, lock, pg_replay,
};

/// The `SSLRequest` packet: length 8, then the code 80877103.
pub(crate) const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

pub struct PostgresProxy {
    pub mode: Mode,
    /// TLS for an app that asks for it. Without it the app gets `N`, as from a server without TLS.
    pub client_tls: Option<LoopbackTls>,
}

impl PostgresProxy {
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        Self { mode, client_tls: None }
    }
}

impl WireProxy for PostgresProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, tls } => {
                let tls = (tls.as_deref(), self.client_tls.as_ref());
                record(Box::new(client), upstream, tls, hub, stats).await
            }
            Mode::Replay => {
                pg_replay::replay(Box::new(client), self.client_tls.as_ref(), hub, stats).await
            }
        }
    }
}

/// Says once per process that the TLS of the app ends at the proxy, which checks nothing.
fn warn_unverified() {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        eprintln!(
            "reproit: the app uses TLS to the proxy, but the proxy does not check the certificate \
             of the Postgres server. To check it, add sslmode=verify-full to the database URL or \
             set [proxy] upstream_ca, and do not set [proxy] postgres_tls to \"prefer\" or \"off\"."
        );
    }
}

/// Opens the upstream socket and says whether it is encrypted. With `tls`, it asks the server for
/// TLS first. A server without TLS is an error when TLS is required (`sslmode=require`), and gets
/// plaintext when it is not (`sslmode=prefer`).
async fn open_upstream(
    upstream: &str,
    tls: Option<&UpstreamTls>,
    stats: &Stats,
) -> Result<(Box<dyn Io>, bool), ProxyError> {
    let mut tcp = connect_upstream(upstream, stats).await?;
    let Some(tls) = tls else { return Ok((Box::new(tcp), false)) };
    let answer = within(async {
        tcp.write_all(&SSL_REQUEST).await?;
        Ok(tcp.read_u8().await?)
    });
    let failed = match answer.await {
        Ok(b'S') => match within(tls.connect(tcp)).await {
            Ok(stream) => return Ok((Box::new(stream), true)),
            Err(err) => err,
        },
        Ok(b'N') if !tls.required => return Ok((Box::new(tcp), false)),
        Ok(_) => {
            let why = tls.required_by.unwrap_or("SSL is required");
            ProxyError::Tls(format!("the server does not support SSL, but {why}"))
        }
        Err(err) => err,
    };
    if tls.required {
        stats.warn_connect(upstream, &failed);
        return Err(failed);
    }
    Ok((Box::new(connect_upstream(upstream, stats).await?), false))
}

/// Answers the `SSLRequest` of an app: `S` and a handshake with `tls`, or `N` without it.
pub(crate) async fn answer_ssl(
    mut client: Box<dyn Io>,
    tls: Option<&LoopbackTls>,
    unread: &[u8],
) -> Result<Box<dyn Io>, ProxyError> {
    let Some(tls) = tls else {
        client.write_all(b"N").await?;
        return Ok(client);
    };
    if !unread.is_empty() {
        return Err(ProxyError::Malformed("bytes after an SSLRequest"));
    }
    let acceptor = tls.acceptor()?;
    client.write_all(b"S").await?;
    Ok(Box::new(within(async { Ok(acceptor.accept(client).await?) }).await?))
}

async fn record(
    mut client: Box<dyn Io>,
    upstream: &str,
    (tls, client_tls): (Option<&UpstreamTls>, Option<&LoopbackTls>),
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut cbuf = Vec::new();
    let mut opened = None;
    let startup = loop {
        match read_frame(&mut client, &mut cbuf, startup_frame).await {
            Ok(Some(Startup::Ssl)) if opened.is_none() => {
                let server = open_upstream(upstream, tls, &stats).await;
                // The server has no TLS and the URL does not need it. The app gets the same `N`
                // and decides, so an app that needs TLS never gets a plaintext upstream unseen.
                let refused = tls.is_some() && matches!(server, Ok((_, false)));
                opened = Some(server);
                let client_tls = client_tls.filter(|_| !refused);
                let checked = tls.is_some_and(|tls| tls.verifies);
                if client_tls.is_some() && !checked && matches!(opened, Some(Ok(_))) {
                    warn_unverified();
                }
                client =
                    answer_ssl(client, client_tls, &cbuf).await.map_err(std::io::Error::other)?;
            }
            Ok(Some(Startup::Ssl | Startup::GssEnc)) => client.write_all(b"N").await?,
            Ok(Some(packet)) => break Some(packet),
            Ok(None) => return Ok(()),
            Err(_) => break None,
        }
    };
    let opened = match opened {
        Some(opened) => opened,
        None => open_upstream(upstream, tls, &stats).await,
    };
    let mut server = match opened {
        Ok((server, _)) => server,
        Err(err) => {
            // The app waits for an answer to its startup packet, so it gets the reason.
            if tls.is_some() && matches!(startup, Some(Startup::Message(_))) {
                let text = format!("reproit: upstream connection failed: {err}");
                client.write_all(&error_response("08001", &text)).await?;
                client.shutdown().await?;
            }
            return Err(std::io::Error::other(err));
        }
    };
    let raw = match startup {
        Some(Startup::Cancel(raw)) => {
            // The shutdown flushes TLS records that would be lost when the stream drops.
            server.write_all(&raw).await?;
            return server.shutdown().await;
        }
        Some(Startup::Message(raw)) => raw,
        _ => {
            let rec = Recorder::new(Protocol::Postgres, hub, stats);
            rec.stop("postgres startup message");
            return relay_both(client, server, &cbuf, &[], Some(&rec)).await;
        }
    };
    server.write_all(&raw).await?;
    let rec = Arc::new(Recorder::new(Protocol::Postgres, hub, stats));
    let mut sbuf = Vec::new();
    match relay_auth(&mut client, &mut server, &mut cbuf, &mut sbuf).await {
        Ok(Some(wire)) => {
            let reply = Reply::Postgres { wire: Body::from_bytes(&wire) };
            rec.record(Attribution::Dropped, Call::Postgres { steps: vec![] }, reply, true);
        }
        // Authentication failed or the server closed: nothing to record.
        Ok(None) => return relay_both(client, server, &cbuf, &sbuf, None).await,
        // A socket broke, for example because the app dropped a request while its pool logged in.
        // The connection never carried a call, so no op misses one.
        Err(ProxyError::Io(err)) => return Err(err),
        Err(err) => {
            rec.stop(reason(&err));
            return relay_both(client, server, &cbuf, &sbuf, Some(&rec)).await;
        }
    }
    let ends = Arc::new(Mutex::new(VecDeque::new()));
    let mut up = ClientSide {
        rec: Arc::clone(&rec),
        trip: Trip::default(),
        sent: Vec::new(),
        ends: Arc::clone(&ends),
    };
    let reply = Vec::new();
    let mut down = ServerSide { rec: Arc::clone(&rec), reply, ends, done: 0, held: None };
    let client = tokio::io::split(client);
    let pumped = pump_halves(client, server, (cbuf, sbuf), (&mut up, &mut down), &rec).await;
    if let Some(held) = down.held.take() {
        rec.finish(Reply::Postgres { wire: Body::from_bytes(&held) })
            .map_err(std::io::Error::other)?;
    }
    pumped
}

/// Relays authentication until the first `ReadyForQuery`. Returns the `ParameterStatus`,
/// `BackendKeyData`, and `ReadyForQuery` bytes, or `None` when authentication did not finish.
async fn relay_auth(
    client: &mut Box<dyn Io>,
    server: &mut Box<dyn Io>,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, ProxyError> {
    let mut wire = Vec::new();
    let mut removed_binding = false;
    loop {
        let Some(mut frame) = read_frame(server, sbuf, pg_frame).await? else { return Ok(None) };
        if frame.tag == b'R' {
            let offered = frame.body.len();
            frame.body = without_channel_binding(frame.body);
            removed_binding |= frame.body.len() < offered;
        }
        let bytes = encode_msg(frame.tag, &frame.body);
        client.write_all(&bytes).await?;
        match frame.tag {
            b'R' if auth_needs_reply(&frame) => {
                let Some(answer) = read_frame(client, cbuf, pg_frame).await? else {
                    return Ok(None);
                };
                if removed_binding && says_no_binding_offered(&answer) {
                    client.write_all(&error_response("08001", BINDING_HELP)).await?;
                    return Ok(None);
                }
                server.write_all(&encode_msg(answer.tag, &answer.body)).await?;
            }
            b'S' => wire.extend_from_slice(&bytes),
            b'K' => {
                // The secret after the process ID can cancel queries of this live session.
                let secret = frame.body.len().min(4);
                frame.body[secret..].fill(0);
                wire.extend_from_slice(&encode_msg(frame.tag, &frame.body));
            }
            b'Z' => {
                wire.extend_from_slice(&bytes);
                return Ok(Some(wire));
            }
            b'E' => return Ok(None),
            b'R' | b'N' | b'v' => {}
            _ => return Err(ProxyError::Unsupported("postgres startup message")),
        }
    }
}

/// An `AuthenticationSASL` body without the `-PLUS` mechanisms. The client talks to the proxy
/// in plaintext, so channel binding to the server's TLS cannot work, and libpq refuses a server
/// that offers it on a plaintext connection. Other bodies are returned unchanged.
fn without_channel_binding(body: Vec<u8>) -> Vec<u8> {
    let Some(([0, 0, 0, 10], list)) = body.split_first_chunk::<4>() else { return body };
    let names: Vec<&[u8]> = list.split(|b| *b == 0).filter(|name| !name.is_empty()).collect();
    if !names.iter().any(|name| name.ends_with(b"-PLUS")) {
        return body;
    }
    let mut out = 10u32.to_be_bytes().to_vec();
    for name in names.into_iter().filter(|name| !name.ends_with(b"-PLUS")) {
        out.extend_from_slice(name);
        out.push(0);
    }
    out.push(0);
    out
}

const BINDING_HELP: &str = "reproit: this driver uses TLS to the proxy and checks for SCRAM \
    channel binding, which cannot pass a proxy. Add sslmode=require to the database URL (the \
    proxy then keeps TLS to the server), or set channel_binding=disable in the app";

/// A SCRAM first message with the flag `y`: the client could bind the channel, but saw no offer.
/// The server did offer it and ends such a login as a downgrade attack, with an error that says
/// nothing of the proxy. The flag is part of the signed exchange, so the proxy cannot change it.
fn says_no_binding_offered(frame: &PgFrame) -> bool {
    // `SASLInitialResponse`: the mechanism, a zero byte, the length (4 bytes), then the message.
    let end = frame.body.iter().position(|b| *b == 0);
    end.is_some_and(|end| {
        frame.body[..end] == *b"SCRAM-SHA-256" && frame.body.get(end + 5) == Some(&b'y')
    })
}

/// Authentication requests that the client answers: cleartext, MD5, GSS, SSPI, SASL.
fn auth_needs_reply(frame: &PgFrame) -> bool {
    matches!(frame.body.get(..4), Some([0, 0, 0, 3 | 5 | 7 | 8 | 9 | 10 | 11]))
}

pub(crate) async fn relay_both(
    mut client: impl Io,
    mut server: Box<dyn Io>,
    to_server: &[u8],
    to_client: &[u8],
    lose: Option<&Recorder>,
) -> std::io::Result<()> {
    server.write_all(to_server).await?;
    client.write_all(to_client).await?;
    relay_pair(&mut client, &mut server, lose).await
}

/// Where the server's reply to a queued round trip ends.
#[derive(Clone, Copy, Debug)]
enum ReplyEnd {
    /// At `ReadyForQuery`: the round trip ended with Sync or Query. `empty` is a round trip
    /// without a statement, which record does not keep.
    Ready { empty: bool },
    /// After this many completion messages, or at an error: a round trip that the client
    /// flushed. The server sends no `ReadyForQuery` until the client sends Sync.
    Flushed(usize),
}

/// The end of each queued round trip, and its messages that the server answers before Sync.
type Ends = Arc<Mutex<VecDeque<(ReplyEnd, Vec<Sent>)>>>;

/// Client to server: forwards each message at once, and queues the call at Sync, at Query, or
/// at a Flush after messages that the server answers before Sync.
struct ClientSide {
    rec: Arc<Recorder>,
    trip: Trip,
    /// The messages of the round trip in progress that the server answers before Sync.
    sent: Vec<Sent>,
    ends: Ends,
}

impl Direction for ClientSide {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = pg_frame(buf)? else { return Ok(Step::More) };
        let mut msg = parse_frontend(&frame)?;
        if matches!(msg, FrontendMsg::Hold(_)) && !lock(&self.ends).is_empty() {
            // A reply is still due, so this can be a row of a COPY, which the server must get.
            return Err(ProxyError::Unsupported("postgres client message"));
        }
        let changed = self.trip.feed(&mut msg)?;
        if matches!(msg, FrontendMsg::Hold(_)) {
            return Ok(Step::Consumed(used));
        }
        self.sent.extend(self.trip.sent(&msg));
        let flushed = msg == FrontendMsg::Flush && !self.sent.is_empty();
        if flushed || matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. }) {
            let trip = self.trip.finish();
            // Queued before the bytes go out, so the reply always finds its call.
            // A round trip without a statement (Close, Sync) has a reply the protocol fixes and
            // would get the startup key, so it is paired but not recorded.
            let empty = trip.is_empty();
            let call = (!empty).then_some(trip.call);
            self.rec.push(call, trip.tag.as_ref(), trip.support)?;
            let sent = std::mem::take(&mut self.sent);
            let end =
                if flushed { ReplyEnd::Flushed(sent.len()) } else { ReplyEnd::Ready { empty } };
            lock(&self.ends).push_back((end, sent));
        }
        match msg.encode_sql_msg().filter(|_| changed) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => out.extend_from_slice(&buf[..used]),
        }
        Ok(Step::Consumed(used))
    }
}

/// Server to client: forwards each message at once, and records the round trip's bytes where
/// its `ReplyEnd` says. Only an error waits for its `ReadyForQuery`, which Postgres can send some
/// microseconds later: an app that fails on the error could end its operation in between, and the
/// capture would miss the query that failed. The error stays unread in the pump until then, so a
/// server that closes instead (a fatal error) still gets it to the app.
struct ServerSide {
    rec: Arc<Recorder>,
    reply: Vec<u8>,
    ends: Ends,
    /// The completion messages so far of the round trip.
    done: usize,
    /// The reply of the last flushed round trip, kept until the next reply ends. When that is
    /// the Sync of an empty round trip, its `ReadyForQuery` goes on the end of this reply, so
    /// replay sends the real transaction status at that Sync and not a stale one.
    held: Option<Vec<u8>>,
}

impl ServerSide {
    /// True for a message that answers no call, which reaches the app and never a capture. A
    /// `NotificationResponse` comes at any time and carries the payload of another session or
    /// request, also in the middle of a reply. A notice, a changed parameter, or a fatal error on
    /// a connection with no call would end up in the reply to the next call.
    fn is_unasked(&self, tag: u8) -> bool {
        tag == b'A' || matches!(tag, b'N' | b'S' | b'E') && lock(&self.ends).is_empty()
    }

    /// True when the client already sent a Sync or a Query, so that the server ends its reply with
    /// `ReadyForQuery`, also after an error.
    fn ready_follows(&self) -> bool {
        lock(&self.ends).iter().any(|(end, _)| matches!(end, ReplyEnd::Ready { .. }))
    }
}

/// True when `buf` holds a complete `ReadyForQuery`.
fn holds_ready(mut buf: &[u8]) -> Result<bool, ProxyError> {
    while let Some((frame, used)) = pg_frame(buf)? {
        if frame.tag == b'Z' {
            return Ok(true);
        }
        buf = &buf[used..];
    }
    Ok(false)
}

/// Backend messages of the query phase. COPY responses and anything else fail open.
const BACKEND_TAGS: &[u8] = b"123ACDEIKNnRSsTtVZv";

impl Direction for ServerSide {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = pg_frame(buf)? else { return Ok(Step::More) };
        if !BACKEND_TAGS.contains(&frame.tag) {
            return Err(ProxyError::Unsupported("postgres backend message"));
        }
        check_size(self.reply.len() + used)?;
        if frame.tag == b'E' && self.ready_follows() && !holds_ready(&buf[used..])? {
            return Ok(Step::More);
        }
        let bytes = &buf[..used];
        if self.is_unasked(frame.tag) {
            out.extend_from_slice(bytes);
            return Ok(Step::Consumed(used));
        }
        self.reply.extend_from_slice(bytes);
        let mut ends = lock(&self.ends);
        let mut skipped = 0;
        if frame.tag == b'Z' {
            // After an error the server skips to Sync, so the round trips that the client flushed
            // in between never get a reply. `Z` belongs to the first `Ready`.
            let ready = ends.iter().position(|(end, _)| matches!(end, ReplyEnd::Ready { .. }));
            skipped = ready.unwrap_or(0);
            ends.drain(..skipped);
        }
        if let Some((_, sent)) = ends.front() {
            // Only the capture gets it: the app knows the columns.
            self.reply.extend(undescribed(sent, self.done, &frame).unwrap_or_default());
        }
        self.done += usize::from(completes(frame.tag));
        let complete = match ends.front() {
            Some((ReplyEnd::Flushed(count), _)) => frame.tag == b'E' || self.done >= *count,
            Some((ReplyEnd::Ready { .. }, _)) | None => frame.tag == b'Z',
        };
        if complete {
            let end = ends.pop_front().map(|(end, _)| end);
            drop(ends);
            self.done = 0;
            let wire = std::mem::take(&mut self.reply);
            if let Some(mut held) = self.held.take() {
                if matches!(end, Some(ReplyEnd::Ready { empty: true })) {
                    held.extend_from_slice(bytes);
                }
                self.rec.finish(Reply::Postgres { wire: Body::from_bytes(&held) })?;
            }
            // After `held`, which is older in the queue.
            for _ in 0..skipped {
                self.rec.discard();
            }
            match end {
                Some(ReplyEnd::Flushed(_)) => self.held = Some(wire),
                _ => self.rec.finish(Reply::Postgres { wire: Body::from_bytes(&wire) })?,
            }
        }
        out.extend_from_slice(bytes);
        Ok(Step::Consumed(used))
    }
}
