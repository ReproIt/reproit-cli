//! The MongoDB proxy. One call is one command and its reply document, paired by `responseTo`.
//! Record removes the op tag `comment` before it forwards a command and the `TOPOLOGY` fields
//! from `hello` replies. Compression is never offered, so `OP_COMPRESSED`, an exhaust stream,
//! or any message that the proxy cannot read makes the connection fail open. Replay is the
//! server: recorded replies get a new header, and a command with none gets an error.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use reproit_record::{Answer, Body, Call, Protocol, Reply};
use tokio::net::TcpStream;

use crate::mongo_bson::{raw, without};
use crate::mongo_wire::{
    Command, CommandKind, EXHAUST_ALLOWED, Header, MORE_TO_COME, OP_MSG, OP_QUERY, OP_REPLY,
    TOPOLOGY, encode_op_msg, encode_reply, mongo_message, neutral_hello, parse_op_msg,
    parse_op_query, read_command, reply_doc, status_reply,
};
use crate::pump::{Direction, Recorder, Step, pump, pump_both};

use crate::{Attribution, Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_upstream};

/// Requests on one connection that wait for a reply. Drivers send one at a time.
const MAX_PENDING: usize = 1024;
/// MongoDB error code 1 (`InternalError`): drivers do not retry it.
const DIVERGED: (i32, &str, &str) = (1, "InternalError", "reproit replay diverged");
const NO_AUTH: (i32, &str, &str) =
    (18, "AuthenticationFailed", "reproit replay does not log in: remove the user from the URL");

pub struct MongoProxy {
    pub mode: Mode,
}

impl WireProxy for MongoProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, tls } => {
                let tcp = connect_upstream(upstream, &stats).await?;
                let server: Box<dyn Io> = match tls {
                    // TLS from the first byte, as `tls=true` asks. A failed handshake ends the
                    // connection, as the real server would.
                    Some(tls) => Box::new(tls.connect(tcp).await.map_err(std::io::Error::other)?),
                    None => Box::new(tcp),
                };
                record(client, server, hub, stats).await
            }
            Mode::Replay => {
                let (reader, writer) = client.into_split();
                let mut replayer = Replayer { hub, stats, next_id: 0 };
                pump(reader, writer, Vec::new(), &mut replayer, None, None).await
            }
        }
    }
}

struct Pending {
    call: Option<(Call, Attribution)>,
    kind: CommandKind,
}

/// The record state that both directions of a connection share.
struct Shared {
    rec: Recorder,
    pending: Mutex<HashMap<i32, Pending>>,
}

async fn record(
    client: TcpStream,
    server: Box<dyn Io>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let rec = Recorder::new(Protocol::Mongo, hub, stats);
    let shared = Arc::new(Shared { rec, pending: Mutex::default() });
    let mut up = Requests(Arc::clone(&shared));
    let mut down = Replies(Arc::clone(&shared));
    pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &shared.rec).await
}

/// A request: the command, its flags, and the bytes to send upstream when they changed.
fn read_request(msg: &[u8], head: Header) -> Result<(Command, u32, Option<Vec<u8>>), ProxyError> {
    match head.op_code {
        OP_MSG => {
            let parsed = parse_op_msg(msg)?;
            let command = read_command(None, parsed.body, &parsed.sequences)?;
            let forward = command
                .stripped
                .as_ref()
                .map(|body| encode_op_msg(head, parsed.flags, body.as_bytes(), &parsed.sequences));
            Ok((command, parsed.flags, forward))
        }
        OP_QUERY => {
            let (db, query) = parse_op_query(msg)?;
            Ok((read_command(Some(db), query, &[])?, 0, None))
        }
        _ => Err(ProxyError::Unsupported("mongo opcode")),
    }
}

struct Requests(Arc<Shared>);

impl Direction for Requests {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((head, len)) = mongo_message(buf)? else { return Ok(Step::More) };
        let msg = &buf[..len];
        let (command, flags, forward) = read_request(msg, head)?;
        if flags & EXHAUST_ALLOWED != 0
            || (head.op_code == OP_QUERY && command.kind != CommandKind::Hello)
        {
            return Err(ProxyError::Unsupported("mongo exhaust or legacy query"));
        }
        // A `moreToCome` request (an unacknowledged write) gets no reply, so it is not recorded.
        if flags & MORE_TO_COME == 0 {
            let mut pending = self.0.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.len() >= MAX_PENDING || pending.contains_key(&head.request_id) {
                return Err(ProxyError::Unsupported("mongo requests without replies"));
            }
            let support = command.kind != CommandKind::App;
            let call = (command.kind != CommandKind::Auth)
                .then(|| (command.call, self.0.rec.attribute(command.tag.as_ref(), support)));
            pending.insert(head.request_id, Pending { call, kind: command.kind });
        }
        out.extend_from_slice(forward.as_deref().unwrap_or(msg));
        Ok(Step::Consumed(len))
    }
}

struct Replies(Arc<Shared>);

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((head, len)) = mongo_message(buf)? else { return Ok(Step::More) };
        let msg = &buf[..len];
        let doc = reply_doc(msg, head.op_code)?;
        let pending =
            self.0.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&head.response_to);
        let pending = pending.ok_or(ProxyError::Unsupported("mongo reply with no request"))?;
        let encode =
            |doc: &[u8]| encode_reply(head.op_code, head.request_id, head.response_to, doc);
        let (to_app, recorded) = if pending.kind == CommandKind::Hello {
            let clean = without(doc, TOPOLOGY)?;
            // The recorded copy has no SCRAM first step, so a capture holds no login data.
            let recorded = without(&clean, &["speculativeAuthenticate"])?.into_bytes();
            (Some(encode(clean.as_bytes())), recorded)
        } else {
            (None, doc.as_bytes().to_vec())
        };
        if let Some((call, attribution)) = pending.call {
            let reply = Reply::Mongo { wire: Body::from_bytes(&recorded) };
            self.0.rec.record(attribution, call, reply, pending.kind != CommandKind::App);
        }
        out.extend_from_slice(to_app.as_deref().unwrap_or(msg));
        Ok(Step::Consumed(len))
    }
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    next_id: i32,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((head, len)) = mongo_message(buf)? else { return Ok(Step::More) };
        let (command, flags, _) = read_request(&buf[..len], head)?;
        if flags & MORE_TO_COME != 0 {
            return Ok(Step::Consumed(len));
        }
        self.stats.add_call();
        let doc = match self.answer(&command) {
            Ok(doc) => doc,
            Err(after_ms) => return Ok(Step::Hangup { after_ms }),
        };
        let op_code = if head.op_code == OP_QUERY { OP_REPLY } else { OP_MSG };
        self.next_id = self.next_id.wrapping_add(1);
        out.extend(encode_reply(op_code, self.next_id, head.request_id, &doc));
        Ok(Step::Consumed(len))
    }
}

impl Replayer {
    /// The recorded reply or the answer document.
    fn reply(replayed: Option<Replayed>) -> Option<Vec<u8>> {
        let doc = match replayed? {
            Replayed::Recorded(Reply::Mongo { wire }) => wire.to_bytes().ok()?,
            Replayed::Answer(Answer::Mongo(doc)) => {
                bson::Document::try_from(doc).ok()?.to_vec().ok()?
            }
            _ => return None,
        };
        raw(&doc).is_ok().then_some(doc)
    }

    /// The reply document, or the wait of an injected fault that ends the connection.
    fn answer(&self, command: &Command) -> Result<Vec<u8>, u64> {
        let call = &command.call;
        Ok(match command.kind {
            CommandKind::Hello => {
                Self::reply(self.hub.replay_setup(call)).unwrap_or_else(neutral_hello)
            }
            CommandKind::Support => status_reply(None),
            CommandKind::Auth => status_reply(Some(NO_AUTH)),
            CommandKind::App => {
                let replayed = self.hub.replay(call);
                if let Some(Replayed::Answer(Answer::Fault { fault, .. })) = &replayed {
                    return Err(fault.after_ms());
                }
                Self::reply(replayed).unwrap_or_else(|| {
                    self.stats.add_divergent();
                    status_reply(Some(DIVERGED))
                })
            }
        })
    }
}
