//! The Redis proxy. One call is one command and its reply frame. Record pairs commands and
//! replies through a FIFO, so pipelined clients work. Pub/sub, MONITOR, push frames, and
//! `CLIENT REPLY` break the one-reply-per-command rule, so they make the connection fail open.

use std::sync::Arc;

use reproit_record::{Answer, Body, Call, Protocol, Reply};
use tokio::net::TcpStream;

use crate::pump::{Direction, Recorder, Step, pump};
use crate::resp::{ReplyFrame, encode_value, parse_command, reply_frame};
use crate::{Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_upstream};

const SETUP: &[&str] = &["HELLO", "AUTH", "SELECT", "CLIENT", "PING", "READONLY"];
const NO_REPLY_PAIRING: &[&str] = &["SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE", "MONITOR"];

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
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = tokio::io::split(server);
    let mut up = Commands { rec: Arc::clone(&rec) };
    let mut down = Replies { rec: Arc::clone(&rec) };
    let relay = Some((&rec.gate, &*rec.stats));
    let (a, b) = tokio::join!(
        pump(client_read, server_write, Vec::new(), &mut up, relay),
        pump(server_read, client_write, Vec::new(), &mut down, relay),
    );
    a.and(b)
}

fn command_name(args: &[Vec<u8>]) -> String {
    args.first().map(|name| String::from_utf8_lossy(name).to_ascii_uppercase()).unwrap_or_default()
}

fn redis_call(args: &[Vec<u8>]) -> Call {
    Call::Redis { args: args.iter().map(|arg| Body::from_bytes(arg)).collect() }
}

struct Commands {
    rec: Arc<Recorder>,
}

impl Direction for Commands {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((args, used)) = parse_command(buf)? else {
            return Ok(Step::More);
        };
        if !args.is_empty() {
            let name = command_name(&args);
            let client_reply = name == "CLIENT"
                && args.get(1).is_some_and(|sub| sub.eq_ignore_ascii_case(b"REPLY"));
            if client_reply || NO_REPLY_PAIRING.contains(&name.as_str()) {
                return Err(ProxyError::Unsupported("redis command without one reply"));
            }
            let support = SETUP.contains(&name.as_str());
            self.rec.push(Some(redis_call(&args)), None, support)?;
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
        let Some((kind, used)) = reply_frame(buf)? else {
            return Ok(Step::More);
        };
        if kind == ReplyFrame::Push {
            return Err(ProxyError::Unsupported("redis push frame"));
        }
        let bytes = &buf[..used];
        self.rec.finish(Reply::Redis { wire: Body::from_bytes(bytes) })?;
        out.extend_from_slice(bytes);
        Ok(Step::Consumed(used))
    }
}

async fn replay(client: TcpStream, hub: Arc<dyn Hub>, stats: Arc<Stats>) -> std::io::Result<()> {
    let (reader, writer) = client.into_split();
    let mut replayer = Replayer { hub, stats, resp3: false };
    pump(reader, writer, Vec::new(), &mut replayer, None).await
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
        let hello3 = name == "HELLO" && args.get(1).is_some_and(|v| v.as_slice() == b"3");
        self.stats.add_call();
        let call = redis_call(&args);
        let setup = SETUP.contains(&name.as_str());
        let reply = match if setup { self.hub.replay_setup(&call) } else { self.hub.replay(&call) }
        {
            Some(Replayed::Recorded(Reply::Redis { wire })) => wire.to_bytes().ok(),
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
