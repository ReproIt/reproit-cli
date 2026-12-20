//! The Postgres proxy and its record mode. Record relays startup and authentication unchanged
//! (SCRAM works through a transparent relay), then runs two pumps: the client side cuts round
//! trips and removes SQL tags, the server side cuts replies at `ReadyForQuery`. Messages that the
//! client flushes and waits on before Sync (an asyncpg prepare, a cursor's Execute with a row
//! limit) are a round trip of their own, and its reply ends with the reply to its last message.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call, Protocol, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::pg_codec::{FrontendMsg, PgFrame, Startup, encode_msg, parse_frontend, pg_frame};
use crate::pg_codec::{error_response, startup_frame};
use crate::pg_trip::Trip;
use crate::pump::{Direction, Recorder, Step, pump_both, read_frame, relay_pair};
use crate::{
    Attribution, Hub, Io, Mode, ProxyError, Stats, UpstreamTls, WireProxy, check_size,
    connect_upstream, lock, pg_replay,
};

/// The `SSLRequest` packet: length 8, then the code 80877103.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

pub struct PostgresProxy {
    pub mode: Mode,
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
                record(client, upstream, tls.as_deref(), hub, stats).await
            }
            Mode::Replay => pg_replay::replay(client, hub, stats).await,
        }
    }
}

/// Opens the upstream socket. With `tls`, it asks the server for TLS first and refuses to go on
/// in plaintext, as a client with `sslmode=require` does.
async fn open_upstream(
    upstream: &str,
    tls: Option<&UpstreamTls>,
    stats: &Stats,
) -> Result<Box<dyn Io>, ProxyError> {
    let mut tcp = connect_upstream(upstream, stats).await?;
    let Some(tls) = tls else { return Ok(Box::new(tcp)) };
    tcp.write_all(&SSL_REQUEST).await?;
    match tcp.read_u8().await? {
        b'S' => Ok(Box::new(tls.connect(tcp).await?)),
        _ => Err(ProxyError::Tls("the server does not support SSL, but SSL is required".into())),
    }
}

async fn record(
    mut client: TcpStream,
    upstream: &str,
    tls: Option<&UpstreamTls>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut cbuf = Vec::new();
    let startup = loop {
        match read_frame(&mut client, &mut cbuf, startup_frame).await {
            Ok(Some(Startup::Ssl | Startup::GssEnc)) => client.write_all(b"N").await?,
            Ok(Some(packet)) => break Some(packet),
            Ok(None) => return Ok(()),
            Err(_) => break None,
        }
    };
    let mut server = match open_upstream(upstream, tls, &stats).await {
        Ok(server) => server,
        Err(err) => {
            // The app waits for an answer to its startup packet, so it gets the reason.
            if tls.is_some() && matches!(startup, Some(Startup::Message(_))) {
                let text = format!("reproit: upstream TLS failed: {err}");
                client.write_all(&error_response("08001", &text)).await?;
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
            stats.add_fail_open();
            return relay_both(client, server, &cbuf, &[]).await;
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
        Ok(None) => return relay_both(client, server, &cbuf, &sbuf).await,
        Err(_) => {
            rec.gate.trip(&rec.stats);
            return relay_both(client, server, &cbuf, &sbuf).await;
        }
    }
    let ends = Arc::new(Mutex::new(VecDeque::new()));
    let mut up = ClientSide {
        rec: Arc::clone(&rec),
        trip: Trip::default(),
        replies: 0,
        ends: Arc::clone(&ends),
    };
    let reply = Vec::new();
    let mut down = ServerSide { rec: Arc::clone(&rec), reply, ends, done: 0, held: None };
    let pumped = pump_both(client, server, (cbuf, sbuf), (&mut up, &mut down), &rec).await;
    if let Some(held) = down.held.take() {
        rec.finish(Reply::Postgres { wire: Body::from_bytes(&held) })
            .map_err(std::io::Error::other)?;
    }
    pumped
}

/// Relays authentication until the first `ReadyForQuery`. Returns the `ParameterStatus`,
/// `BackendKeyData`, and `ReadyForQuery` bytes, or `None` when authentication did not finish.
async fn relay_auth(
    client: &mut TcpStream,
    server: &mut Box<dyn Io>,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, ProxyError> {
    let mut wire = Vec::new();
    loop {
        let Some(mut frame) = read_frame(server, sbuf, pg_frame).await? else { return Ok(None) };
        if frame.tag == b'R' {
            frame.body = without_channel_binding(frame.body);
        }
        let bytes = encode_msg(frame.tag, &frame.body);
        client.write_all(&bytes).await?;
        match frame.tag {
            b'R' if auth_needs_reply(&frame) => {
                let Some(answer) = read_frame(client, cbuf, pg_frame).await? else {
                    return Ok(None);
                };
                server.write_all(&encode_msg(answer.tag, &answer.body)).await?;
            }
            b'S' | b'K' => wire.extend_from_slice(&bytes),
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

/// Authentication requests that the client answers: cleartext, MD5, GSS, SSPI, SASL.
fn auth_needs_reply(frame: &PgFrame) -> bool {
    matches!(frame.body.get(..4), Some([0, 0, 0, 3 | 5 | 7 | 8 | 9 | 10 | 11]))
}

pub(crate) async fn relay_both(
    mut client: TcpStream,
    mut server: Box<dyn Io>,
    to_server: &[u8],
    to_client: &[u8],
) -> std::io::Result<()> {
    server.write_all(to_server).await?;
    client.write_all(to_client).await?;
    relay_pair(&mut client, &mut server).await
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

type Ends = Arc<Mutex<VecDeque<ReplyEnd>>>;

/// Client to server: forwards each message at once, and queues the call at Sync, at Query, or
/// at a Flush after messages that the server answers before Sync.
struct ClientSide {
    rec: Arc<Recorder>,
    trip: Trip,
    /// The messages of the round trip in progress that the server answers before Sync.
    replies: usize,
    ends: Ends,
}

impl Direction for ClientSide {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = pg_frame(buf)? else { return Ok(Step::More) };
        let mut msg = parse_frontend(&frame)?;
        let changed = self.trip.feed(&mut msg)?;
        self.replies += usize::from(msg.answered_before_sync());
        let flushed = msg == FrontendMsg::Flush && self.replies > 0;
        if flushed || matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. }) {
            let trip = self.trip.finish();
            // Queued before the bytes go out, so the reply always finds its call.
            // A round trip without a statement (Close, Sync) has a reply the protocol fixes and
            // would get the startup key, so it is paired but not recorded.
            let empty = trip.is_empty();
            let call = (!empty).then_some(trip.call);
            self.rec.push(call, trip.tag.as_ref(), trip.support)?;
            let end =
                if flushed { ReplyEnd::Flushed(self.replies) } else { ReplyEnd::Ready { empty } };
            lock(&self.ends).push_back(end);
            self.replies = 0;
        }
        match msg.encode_sql_msg().filter(|_| changed) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => out.extend_from_slice(&buf[..used]),
        }
        Ok(Step::Consumed(used))
    }
}

/// Server to client: forwards each message at once, and records the round trip's bytes where
/// its `ReplyEnd` says.
struct ServerSide {
    rec: Arc<Recorder>,
    reply: Vec<u8>,
    ends: Ends,
    /// The completion messages so far of a flushed round trip.
    done: usize,
    /// The reply of the last flushed round trip, kept until the next reply ends. When that is
    /// the Sync of an empty round trip, its `ReadyForQuery` goes on the end of this reply, so
    /// replay sends the real transaction status at that Sync and not a stale one.
    held: Option<Vec<u8>>,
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
        let bytes = &buf[..used];
        self.reply.extend_from_slice(bytes);
        let mut ends = lock(&self.ends);
        let complete = match ends.front() {
            Some(ReplyEnd::Flushed(count)) => {
                // 't' (ParameterDescription) comes before the 'T' or 'n' of a Describe.
                let completes =
                    matches!(frame.tag, b'1' | b'2' | b'T' | b'n' | b'C' | b's' | b'I' | b'3');
                self.done += usize::from(completes);
                frame.tag == b'E' || self.done >= *count
            }
            Some(ReplyEnd::Ready { .. }) | None => frame.tag == b'Z',
        };
        if complete {
            let end = ends.pop_front();
            drop(ends);
            self.done = 0;
            let wire = std::mem::take(&mut self.reply);
            if let Some(mut held) = self.held.take() {
                if matches!(end, Some(ReplyEnd::Ready { empty: true })) {
                    held.extend_from_slice(bytes);
                }
                self.rec.finish(Reply::Postgres { wire: Body::from_bytes(&held) })?;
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
