//! The Postgres proxy and its record mode. Record relays startup and authentication unchanged
//! (SCRAM works through a transparent relay), then runs two pumps: the client side cuts round
//! trips and removes SQL tags, the server side cuts replies at `ReadyForQuery`.

use std::sync::Arc;

use reproit_record::{Body, Call, Protocol, Reply};
use tokio::io::{AsyncWriteExt, copy_bidirectional};
use tokio::net::TcpStream;

use crate::pg_codec::startup_frame;
use crate::pg_codec::{FrontendMsg, PgFrame, Startup, encode_msg, parse_frontend, pg_frame};
use crate::pg_trip::Trip;
use crate::pump::{Direction, Recorder, Step, pump, read_frame};
use crate::{
    Attribution, Hub, Mode, ProxyError, Stats, WireProxy, check_size, connect_upstream, pg_replay,
};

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
            Mode::Record { upstream, .. } => record(client, upstream, hub, stats).await,
            Mode::Replay => pg_replay::replay(client, hub, stats).await,
        }
    }
}

async fn record(
    mut client: TcpStream,
    upstream: &str,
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
    let mut server = connect_upstream(upstream, &stats).await?;
    let raw = match startup {
        Some(Startup::Cancel(raw)) => return server.write_all(&raw).await,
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
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    let mut up = ClientSide { rec: Arc::clone(&rec), trip: Trip::default() };
    let mut down = ServerSide { rec: Arc::clone(&rec), reply: Vec::new() };
    let relay = Some((&rec.gate, &*rec.stats));
    let (a, b) = tokio::join!(
        pump(client_read, server_write, cbuf, &mut up, relay),
        pump(server_read, client_write, sbuf, &mut down, relay),
    );
    a.and(b)
}

/// Relays authentication until the first `ReadyForQuery`. Returns the `ParameterStatus`,
/// `BackendKeyData`, and `ReadyForQuery` bytes, or `None` when authentication did not finish.
async fn relay_auth(
    client: &mut TcpStream,
    server: &mut TcpStream,
    cbuf: &mut Vec<u8>,
    sbuf: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, ProxyError> {
    let mut wire = Vec::new();
    loop {
        let Some(frame) = read_frame(server, sbuf, pg_frame).await? else {
            return Ok(None);
        };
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

/// Authentication requests that the client answers: cleartext, MD5, GSS, SSPI, SASL.
fn auth_needs_reply(frame: &PgFrame) -> bool {
    matches!(frame.body.get(..4), Some([0, 0, 0, 3 | 5 | 7 | 8 | 9 | 10 | 11]))
}

async fn relay_both(
    mut client: TcpStream,
    mut server: TcpStream,
    to_server: &[u8],
    to_client: &[u8],
) -> std::io::Result<()> {
    server.write_all(to_server).await?;
    client.write_all(to_client).await?;
    copy_bidirectional(&mut client, &mut server).await.map(drop)
}

/// Client to server: forwards each message at once, and queues the call at Sync or Query.
struct ClientSide {
    rec: Arc<Recorder>,
    trip: Trip,
}

impl Direction for ClientSide {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = pg_frame(buf)? else {
            return Ok(Step::More);
        };
        let mut msg = parse_frontend(&frame)?;
        let changed = self.trip.feed(&mut msg)?;
        if matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. }) {
            let trip = self.trip.finish();
            // Queued before the bytes go out, so the reply always finds its call.
            // A round trip without a statement (Close, Sync) has a reply the protocol fixes and
            // would get the startup key, so it is paired but not recorded.
            let call = (!trip.is_empty()).then_some(trip.call);
            self.rec.push(call, trip.tag.as_ref(), trip.support)?;
        }
        match msg.encode_sql_msg().filter(|_| changed) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => out.extend_from_slice(&buf[..used]),
        }
        Ok(Step::Consumed(used))
    }
}

/// Server to client: forwards each message at once, and records the round trip's bytes at
/// `ReadyForQuery`.
struct ServerSide {
    rec: Arc<Recorder>,
    reply: Vec<u8>,
}

/// Backend messages of the query phase. COPY responses and anything else fail open.
const BACKEND_TAGS: &[u8] = b"123ACDEIKNnRSsTtVZv";

impl Direction for ServerSide {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = pg_frame(buf)? else {
            return Ok(Step::More);
        };
        if !BACKEND_TAGS.contains(&frame.tag) {
            return Err(ProxyError::Unsupported("postgres backend message"));
        }
        check_size(self.reply.len() + used)?;
        let bytes = &buf[..used];
        if frame.tag == b'Z' {
            let mut wire = std::mem::take(&mut self.reply);
            wire.extend_from_slice(bytes);
            self.rec.finish(Reply::Postgres { wire: Body::from_bytes(&wire) })?;
        } else {
            self.reply.extend_from_slice(bytes);
        }
        out.extend_from_slice(bytes);
        Ok(Step::Consumed(used))
    }
}
