//! The Redis proxy. One call is one command and its reply frame. Record pairs commands and
//! replies through a FIFO, so pipelined clients work. Pub/sub of the app, MONITOR, push frames,
//! and `CLIENT REPLY` break the one-reply-per-command rule, so they make the connection fail open.
//!
//! A tag command ([`Tags`]) names the op of the commands after it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use reproit_record::{Answer, Body, Call, Protocol, RedisValue, Reply};
use tokio::net::TcpStream;

use crate::pump::{Direction, Recorder, Step, pump_both, pump_replay};
use crate::redis_fit::fit;
use crate::redis_hello::{self, server_info};
use crate::redis_local::{Local, is_confirmation, is_control_message, is_handshake};
use crate::redis_tag::Tags;
use crate::resp::{ReplyFrame, encode_value, parse_command, reply_frame};
use crate::{Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_server};

/// Connection setup and checks, kept as support for any connection. ioredis sends `INFO` when it
/// connects (its ready check), so a fresh replay process sends it inside the request.
const SETUP: &[&str] = &["HELLO", "AUTH", "SELECT", "CLIENT", "PING", "READONLY", "INFO"];
/// `CLIENT` forms that set up a connection. Others read or change what the app did. The clients
/// send `MAINT_NOTIFICATIONS` (redis-py, ioredis, node-redis) and `CAPA` (Valkey) on connect.
const CLIENT_SETUP: &[&str] = &[
    "ID",
    "SETINFO",
    "NO-EVICT",
    "NO-TOUCH",
    "TRACKING",
    "CACHING",
    "GETREDIR",
    "MAINT_NOTIFICATIONS",
    "CAPA",
];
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
                let server = connect_server(upstream, tls.as_deref(), &stats).await?;
                record(client, server, hub, stats).await
            }
            Mode::Replay => {
                let (local, tags) = (Local::default(), Tags::default());
                pump_replay(client, &mut Replayer { hub, stats, local, tags }).await
            }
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
    let relayed = Arc::new(AtomicBool::new(false));
    let (local, seen) = (Local::default(), Arc::clone(&relayed));
    let mut up = Commands { rec: Arc::clone(&rec), tags: Tags::default(), local, relayed };
    let mut down = Replies { rec: Arc::clone(&rec), relayed: seen };
    pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &rec).await
}

fn command_name(args: &[Vec<u8>]) -> String {
    args.first().map(|name| String::from_utf8_lossy(name).to_ascii_uppercase()).unwrap_or_default()
}

/// What record mode does with a command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    App,
    /// Connection setup without a value of a request, which goes into every later capture.
    Setup,
    /// `CLIENT SETNAME`: the name can be of a user, and replay answers it without a recording.
    Unrecorded,
}

fn command_kind(name: &str, args: &[Vec<u8>]) -> Kind {
    let sub = args.get(1).map(|sub| String::from_utf8_lossy(sub).to_ascii_uppercase());
    match (name, sub.as_deref()) {
        ("CLIENT", Some("SETNAME")) => Kind::Unrecorded,
        ("CLIENT", Some(sub)) if CLIENT_SETUP.contains(&sub) => Kind::Setup,
        // A `PING` with a message gets that message back.
        ("CLIENT", _) | ("PING", Some(_)) => Kind::App,
        _ if SETUP.contains(&name) || is_handshake(args) => Kind::Setup,
        _ => Kind::App,
    }
}

/// The command as it is recorded and keyed, with each password masked. Record and replay both
/// use it, so a capture holds no password and replay accepts any.
fn redis_call(args: &[Vec<u8>]) -> Call {
    let is = |i: usize, word: &str| {
        args.get(i).is_some_and(|arg| arg.eq_ignore_ascii_case(word.as_bytes()))
    };
    let name = command_name(args);
    let hello_auth = (1..args.len()).find(|&i| is(i, "AUTH"));
    let secret = |i: usize| match name.as_str() {
        // The user name too: a quoted inline password can split into several arguments.
        "AUTH" => i > 0,
        "HELLO" => hello_auth.is_some_and(|at| i > at),
        "MIGRATE" => i > 6 && (is(i - 1, "AUTH") || is(i - 1, "AUTH2") || is(i - 2, "AUTH2")),
        "CONFIG" if is(1, "SET") && i >= 3 && i % 2 == 1 => is_secret_option(&args[i - 1]),
        // Rules that add or remove a password or its hash.
        "ACL" if is(1, "SETUSER") && i >= 3 => {
            matches!(args[i].first(), Some(b'>' | b'<' | b'#' | b'!'))
        }
        _ => false,
    };
    let body = |(i, arg): (usize, &Vec<u8>)| {
        Body::from_bytes(if secret(i) { b"***".as_slice() } else { arg })
    };
    Call::Redis { args: args.iter().enumerate().map(body).collect() }
}

/// `requirepass`, `masterauth`, and the TLS key file passwords.
fn is_secret_option(option: &[u8]) -> bool {
    let option = option.to_ascii_lowercase();
    option.ends_with(b"pass") || option.ends_with(b"auth")
}

fn is_config_get(call: &Call) -> bool {
    let Call::Redis { args } = call else { return false };
    let is = |i: usize, word: &str| {
        let arg = args.get(i).and_then(|arg| arg.to_bytes().ok());
        arg.is_some_and(|arg| arg.eq_ignore_ascii_case(word.as_bytes()))
    };
    is(0, "CONFIG") && is(1, "GET")
}

/// A `CONFIG GET` reply (a flat list or a RESP3 map of names and values) with each password
/// masked. A pattern such as `*` can match them too, so the names in the reply decide.
fn mask_config(reply: &[u8]) -> Vec<u8> {
    let Some(mut pos) = reply.windows(2).position(|w| w == b"\r\n").map(|end| end + 2) else {
        return reply.to_vec();
    };
    let mut out = reply[..pos].to_vec();
    let (mut is_name, mut secret) = (true, false);
    while let Ok(Some((_, used))) = reply_frame(&reply[pos..]) {
        let item = &reply[pos..pos + used];
        if is_name {
            secret = is_secret_option(item.trim_ascii_end());
        }
        out.extend_from_slice(if secret && !is_name { b"$3\r\n***\r\n" } else { item });
        is_name = !is_name;
        pos += used;
    }
    out
}

struct Commands {
    rec: Arc<Recorder>,
    tags: Tags,
    local: Local,
    relayed: Arc<AtomicBool>,
}

impl Direction for Commands {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((args, used)) = parse_command(buf)? else { return Ok(Step::More) };
        if !args.is_empty() {
            let name = command_name(&args);
            if let Some(reply) = self.tags.reply(&name, &args) {
                self.rec.push_local(reply.to_vec())?;
                return Ok(Step::Consumed(used));
            }
            let tag = self.tags.take(&name, &args);
            if let Some(replies) = self.local.replies(&name, &args) {
                // Set before the bytes go out, so the reply always finds it.
                self.relayed.fetch_or(name == "SUBSCRIBE", Ordering::AcqRel);
                for _ in replies {
                    self.rec.push(None, None, false)?;
                }
                out.extend_from_slice(&buf[..used]);
                return Ok(Step::Consumed(used));
            }
            let client_reply = name == "CLIENT"
                && args.get(1).is_some_and(|sub| sub.eq_ignore_ascii_case(b"REPLY"));
            if client_reply || NO_REPLY_PAIRING.contains(&name.as_str()) {
                return Err(ProxyError::Unsupported("redis command without one reply"));
            }
            let kind = command_kind(&name, &args);
            // Inside `MULTI` the reply is `QUEUED`, which no other connection may get.
            let support = kind == Kind::Setup && !self.local.queuing;
            let missing =
                kind != Kind::Unrecorded && !support && self.tags.is_missing(tag.as_ref());
            // `QUIT` reads and changes nothing, so no op misses it.
            if missing && name != "QUIT" {
                self.rec.miss();
            }
            let call = (kind != Kind::Unrecorded && !missing).then(|| redis_call(&args));
            self.rec.push(call, tag.as_ref(), support)?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

struct Replies {
    rec: Arc<Recorder>,
    /// The connection asked for the control channel, so a message on it can come.
    relayed: Arc<AtomicBool>,
}

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((kind, used)) = reply_frame(buf)? else { return Ok(Step::More) };
        // Tag replies queued before this reply go first. If this step fails, they still go out
        // before the raw relay.
        self.rec.take_local(out);
        let bytes = &buf[..used];
        if self.relayed.load(Ordering::Acquire) && is_control_message(bytes) {
            out.extend_from_slice(bytes);
            return Ok(Step::Consumed(used));
        }
        if kind == ReplyFrame::Push && !is_confirmation(bytes) {
            return Err(ProxyError::Unsupported("redis push frame"));
        }
        // A server that does not know `AUTH` or `HELLO` repeats the arguments in its error.
        let echo = bytes.starts_with(b"-ERR unknown command");
        let end = bytes.windows(11).position(|w| w == b", with args").filter(|_| echo);
        let kept = end.map_or_else(|| bytes.to_vec(), |end| [&bytes[..end], b"\r\n"].concat());
        self.rec.finish_with(|call| {
            let masked = is_config_get(call).then(|| mask_config(&kept));
            Reply::Redis { wire: Body::from_bytes(masked.as_ref().unwrap_or(&kept)) }
        })?;
        out.extend_from_slice(bytes);
        // A tag reply that waited only for this reply.
        self.rec.take_local(out);
        Ok(Step::Consumed(used))
    }

    fn settled(&self) -> bool {
        !self.rec.has_local()
    }
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    local: Local,
    tags: Tags,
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
        if let Some(reply) = self.tags.reply(&name, &args) {
            out.extend_from_slice(reply);
            return Ok(Step::Consumed(used));
        }
        let tag = self.tags.take(&name, &args);
        self.stats.add_call();
        if let Some(replies) = self.local.replies(&name, &args) {
            out.extend(replies.concat());
            return Ok(Step::Consumed(used));
        }
        let asked = match redis_hello::protocol(&name, &args) {
            Ok(asked) => asked,
            Err(refusal) => {
                out.extend_from_slice(refusal);
                return Ok(Step::Consumed(used));
            }
        };
        let resp3 = asked.unwrap_or(self.local.resp3);
        let call = redis_call(&args);
        let setup = SETUP.contains(&name.as_str()) || is_handshake(&args);
        let replayed = if setup {
            self.hub.replay_setup(&call)
        } else {
            self.hub.replay_tagged(tag.as_ref(), &call)
        };
        let reply = match replayed {
            Some(Replayed::Recorded(Reply::Redis { wire })) => wire.to_bytes().ok(),
            Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
                return Ok(Step::Hangup { after_ms: fault.after_ms() });
            }
            Some(Replayed::Answer(Answer::Redis(value))) => Some(encode_value(&value, resp3)),
            _ => None,
        };
        // A recorded `HELLO` with no version names the protocol of the recording connection.
        let reply = reply.filter(|_| name != "HELLO" || asked.is_some());
        let reply = reply.unwrap_or_else(|| self.fallback(&name, &args, setup, resp3));
        if reply.starts_with(b"-") {
            out.extend_from_slice(&reply);
        } else {
            self.local.resp3 = resp3;
            let fitted = fit(&args, &reply, resp3);
            out.extend(fitted.unwrap_or_else(|| self.diverged()));
        }
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    /// The reply when replay has none: setup commands get a neutral answer, so a client can
    /// connect, and anything else is a divergence.
    fn fallback(&self, name: &str, args: &[Vec<u8>], setup: bool, resp3: bool) -> Vec<u8> {
        let client_id =
            name == "CLIENT" && args.get(1).is_some_and(|sub| sub.eq_ignore_ascii_case(b"ID"));
        match name {
            "PING" => b"+PONG\r\n".to_vec(),
            "HELLO" => server_info(resp3),
            "CLIENT" if client_id => b":1\r\n".to_vec(),
            "INFO" => b"$0\r\n\r\n".to_vec(),
            "CONFIG" if setup => b"*0\r\n".to_vec(),
            "SENTINEL" | "CLUSTER" if setup => b"-ERR unknown command\r\n".to_vec(),
            "GET" if setup => encode_value(&RedisValue::Null, resp3),
            _ if setup => b"+OK\r\n".to_vec(),
            _ => self.diverged(),
        }
    }

    fn diverged(&self) -> Vec<u8> {
        self.stats.add_divergent();
        b"-ERR reproit replay diverged\r\n".to_vec()
    }
}
