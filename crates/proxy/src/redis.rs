//! The Redis proxy. One call is one command and its reply frame. Record pairs commands and
//! replies through a FIFO, so pipelined clients work. Pub/sub, MONITOR, push frames, and
//! `CLIENT REPLY` break the one-reply-per-command rule, so they make the connection fail open.
//!
//! `REPROIT.OP <op>` tags the next command on the connection with an op ID. The proxy answers
//! it itself and never sends it upstream.

use std::sync::Arc;

use reproit_record::{Answer, Body, Call, OpId, Protocol, Reply};
use tokio::net::TcpStream;

use crate::pump::{Direction, Recorder, Step, pump, pump_both};
use crate::resp::{ReplyFrame, encode_value, parse_command, reply_frame};
use crate::{Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_upstream};

const SETUP: &[&str] = &["HELLO", "AUTH", "SELECT", "CLIENT", "PING", "READONLY"];
const NO_REPLY_PAIRING: &[&str] = &["SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE", "MONITOR"];
const TAG_COMMAND: &str = "REPROIT.OP";
const BAD_TAG: &[u8] = b"-ERR reproit REPROIT.OP takes one op ID of 1 to 64 [A-Za-z0-9_-]\r\n";

pub struct RedisProxy {
    pub mode: Mode,
}

impl WireProxy for RedisProxy {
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
                    // rediss://: TLS from the first byte. A failed handshake ends the
                    // connection, as the real server would.
                    Some(tls) => Box::new(tls.connect(tcp).await.map_err(std::io::Error::other)?),
                    None => Box::new(tcp),
                };
                record(client, server, hub, stats).await
            }
            Mode::Replay => replay(client, hub, stats).await,
        }
    }
}

async fn record(
    client: TcpStream,
    server: Box<dyn Io>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let rec = Arc::new(Recorder::new(Protocol::Redis, hub, stats));
    let mut up = Commands { rec: Arc::clone(&rec), tag: None };
    let mut down = Replies { rec: Arc::clone(&rec) };
    pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &rec).await
}

fn command_name(args: &[Vec<u8>]) -> String {
    args.first().map(|name| String::from_utf8_lossy(name).to_ascii_uppercase()).unwrap_or_default()
}

fn redis_call(args: &[Vec<u8>]) -> Call {
    Call::Redis { args: args.iter().map(|arg| Body::from_bytes(arg)).collect() }
}

/// The op ID of a `REPROIT.OP <op>` command. It must pass the same check as `x-reproit-op`.
fn tag_op(args: &[Vec<u8>]) -> Option<OpId> {
    let [_, op] = args else { return None };
    OpId::try_from(std::str::from_utf8(op).ok()?.to_owned()).ok()
}

fn tag_reply(op: Option<&OpId>) -> &'static [u8] {
    if op.is_some() { b"+OK\r\n" } else { BAD_TAG }
}

struct Commands {
    rec: Arc<Recorder>,
    /// The op ID from `REPROIT.OP`, for the next command only.
    tag: Option<OpId>,
}

impl Direction for Commands {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((args, used)) = parse_command(buf)? else { return Ok(Step::More) };
        if !args.is_empty() {
            let name = command_name(&args);
            if name == TAG_COMMAND {
                let op = tag_op(&args);
                self.rec.push_local(tag_reply(op.as_ref()).to_vec())?;
                self.tag = op;
                return Ok(Step::Consumed(used));
            }
            let tag = self.tag.take();
            let client_reply = name == "CLIENT"
                && args.get(1).is_some_and(|sub| sub.eq_ignore_ascii_case(b"REPLY"));
            if client_reply || NO_REPLY_PAIRING.contains(&name.as_str()) {
                return Err(ProxyError::Unsupported("redis command without one reply"));
            }
            let support = SETUP.contains(&name.as_str());
            self.rec.push(Some(redis_call(&args)), tag.as_ref(), support)?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

struct Replies {
    rec: Arc<Recorder>,
}

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((kind, used)) = reply_frame(buf)? else { return Ok(Step::More) };
        // Tag replies queued before this reply go first. If this step fails, they still go out
        // before the raw relay.
        self.rec.take_local(out);
        if kind == ReplyFrame::Push {
            return Err(ProxyError::Unsupported("redis push frame"));
        }
        let bytes = &buf[..used];
        self.rec.finish(Reply::Redis { wire: Body::from_bytes(bytes) })?;
        out.extend_from_slice(bytes);
        // A client that waits for a tag reply before it sends its next command gets it now.
        self.rec.take_local(out);
        Ok(Step::Consumed(used))
    }

    fn settled(&self) -> bool {
        !self.rec.has_local()
    }
}

async fn replay(client: TcpStream, hub: Arc<dyn Hub>, stats: Arc<Stats>) -> std::io::Result<()> {
    let (reader, writer) = client.into_split();
    let mut replayer = Replayer { hub, stats, resp3: false };
    pump(reader, writer, Vec::new(), &mut replayer, None, None).await
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    /// A `HELLO 3` succeeded on this connection, so answers use RESP3 nulls.
    resp3: bool,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let (args, used) = match parse_command(buf) {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(Step::More),
            Err(err) => {
                out.extend_from_slice(format!("-ERR reproit {err}\r\n").as_bytes());
                return Err(err);
            }
        };
        if args.is_empty() {
            return Ok(Step::Consumed(used));
        }
        let name = command_name(&args);
        if name == TAG_COMMAND {
            out.extend_from_slice(tag_reply(tag_op(&args).as_ref()));
            return Ok(Step::Consumed(used));
        }
        let hello3 = name == "HELLO" && args.get(1).is_some_and(|v| v.as_slice() == b"3");
        self.stats.add_call();
        let call = redis_call(&args);
        let setup = SETUP.contains(&name.as_str());
        let reply = match if setup { self.hub.replay_setup(&call) } else { self.hub.replay(&call) }
        {
            Some(Replayed::Recorded(Reply::Redis { wire })) => wire.to_bytes().ok(),
            Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
                return Ok(Step::Hangup { after_ms: fault.after_ms() });
            }
            Some(Replayed::Answer(Answer::Redis(value))) => Some(encode_value(&value, self.resp3)),
            _ => None,
        };
        let reply = reply.unwrap_or_else(|| self.fallback(&name));
        if hello3 && !reply.starts_with(b"-") {
            self.resp3 = true;
        }
        out.extend_from_slice(&reply);
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    /// The reply when replay has none: setup commands get a neutral answer, so a client can
    /// connect, and anything else is a divergence.
    fn fallback(&self, name: &str) -> Vec<u8> {
        match name {
            "PING" => b"+PONG\r\n".to_vec(),
            "HELLO" => b"-NOPROTO unsupported\r\n".to_vec(),
            _ if SETUP.contains(&name) => b"+OK\r\n".to_vec(),
            _ => {
                self.stats.add_divergent();
                b"-ERR reproit replay diverged\r\n".to_vec()
            }
        }
    }
}
