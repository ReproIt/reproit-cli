//! Replay: a small local stand-in for a Redis that holds a job queue. The queue has its own
//! variable and is not recorded, so there are no replies to give back. The stand-in accepts what
//! Celery and `BullMQ` send to add a job, delivers nothing to a consumer, and never connects
//! anywhere. A read has no true reply here, so it gets an error and the hub hears of it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call};
use tokio::net::TcpStream;

use crate::pump::{Direction, Step, pump_replay};
use crate::resp::{Command, parse_command};
use crate::{Hub, ProxyError, Stats, WireProxy, lock};

/// `CLIENT` forms that clients send when they connect.
const CLIENT_SETUP: &[&str] =
    &["SETNAME", "SETINFO", "MAINT_NOTIFICATIONS", "NO-EVICT", "NO-TOUCH", "TRACKING", "CAPA"];
/// Commands that wait for a message. None comes, so the client waits until replay ends.
const BLOCKING: &[&str] = &[
    "BLPOP",
    "BRPOP",
    "BLMOVE",
    "BRPOPLPUSH",
    "BLMPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "BZMPOP",
    "XREAD",
    "XREADGROUP",
];
/// The version that `BullMQ` checks, and the policy that it warns about.
const INFO: &str = "redis_version:7.4.0\r\nloading:0\r\nmaxmemory_policy:noeviction\r\n";
/// Queued commands, channels, bindings, and scripts that the stand-in keeps at most.
const MAX_KEPT: usize = 10_000;

/// The `BullMQ` scripts that a producer or an idle worker runs.
#[derive(Clone, Copy)]
enum Script {
    AddJob,
    AddScheduler,
    /// `FlowProducer` ends its transaction with it.
    ReleaseParent,
    NextJob,
    StalledJobs,
}

impl Script {
    /// Each script starts with a comment that says what it does. Its name is not on the wire.
    fn of(text: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(&text[..text.len().min(256)]);
        let does = text.trim_start().strip_prefix("--[[")?.trim_start();
        let line = does.lines().next().unwrap_or_default();
        Some(match line {
            _ if line.starts_with("Adds a job scheduler") => Self::AddScheduler,
            _ if line.starts_with("Adds a") && line.contains("job to the queue") => Self::AddJob,
            _ if line.starts_with("Moves a parent out of the waiting-children") => {
                Self::ReleaseParent
            }
            _ if line.starts_with("Move next job to be processed to active") => Self::NextJob,
            _ if line.starts_with("Move stalled jobs to wait") => Self::StalledJobs,
            _ => return None,
        })
    }
}

/// The state that the connections share.
pub struct QueueProxy {
    /// Gives the SHA-1 of a script in hex.
    sha1: fn(&[u8]) -> String,
    /// The queues that Celery bound to each exchange. It reads them back before a publish.
    bindings: Mutex<BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>>,
    /// Scripts by their SHA-1, as `EVALSHA` names them.
    scripts: Mutex<BTreeMap<String, Option<Script>>>,
    ids: AtomicU64,
}

impl QueueProxy {
    #[must_use]
    pub fn new(sha1: fn(&[u8]) -> String) -> Self {
        let (bindings, scripts, ids) = Default::default();
        Self { sha1, bindings, scripts, ids }
    }
}

impl WireProxy for QueueProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        let mut connection = Connection {
            queue: self,
            hub,
            stats,
            resp3: false,
            multi: None,
            channels: BTreeSet::new(),
        };
        pump_replay(client, &mut connection).await
    }
}

struct Connection {
    queue: Arc<QueueProxy>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    resp3: bool,
    /// The commands since `MULTI`.
    multi: Option<Vec<Command>>,
    channels: BTreeSet<Vec<u8>>,
}

fn bulk(bytes: impl AsRef<[u8]>) -> Vec<u8> {
    let bytes = bytes.as_ref();
    [format!("${}\r\n", bytes.len()).as_bytes(), bytes, b"\r\n"].concat()
}

fn int(value: usize) -> Vec<u8> {
    format!(":{value}\r\n").into_bytes()
}

fn list(kind: char, items: &[Vec<u8>]) -> Vec<u8> {
    [format!("{kind}{}\r\n", items.len()).into_bytes(), items.concat()].concat()
}

/// Argument `i` in upper case, or an empty string.
fn word(args: &[Vec<u8>], i: usize) -> String {
    args.get(i).map(|arg| String::from_utf8_lossy(arg).to_ascii_uppercase()).unwrap_or_default()
}

fn ok() -> Vec<u8> {
    b"+OK\r\n".to_vec()
}

impl Direction for Connection {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((args, used)) = parse_command(buf)? else { return Ok(Step::More) };
        if args.is_empty() {
            return Ok(Step::Consumed(used));
        }
        let name = word(&args, 0);
        let waits = BLOCKING.contains(&name.as_str())
            && (!name.starts_with("XREAD") || (1..args.len()).any(|i| word(&args, i) == "BLOCK"));
        if waits && self.multi.is_none() {
            // An idle BullMQ worker or event listener of the app waits here. Any other wait is
            // for a message that the recorded app may have got.
            let consumer = args.iter().any(|a| a.ends_with(b":marker") || a.ends_with(b":events"));
            if !consumer {
                self.hub.queue_read(&name);
            }
            // The command stays unread, so the end of the connection still ends the wait.
            return Ok(Step::More);
        }
        self.stats.add_call();
        let reply = match (name.as_str(), &mut self.multi) {
            ("MULTI", multi) => {
                *multi = Some(Vec::new());
                ok()
            }
            ("DISCARD", multi) => {
                *multi = None;
                ok()
            }
            ("EXEC", multi) => {
                let queued = multi.take().unwrap_or_default();
                let replies: Vec<_> = queued.iter().map(|args| self.reply(args, &queued)).collect();
                list('*', &replies)
            }
            (_, Some(queued)) => {
                check_kept(queued.len())?;
                queued.push(args);
                b"+QUEUED\r\n".to_vec()
            }
            ("SUBSCRIBE" | "PSUBSCRIBE" | "UNSUBSCRIBE" | "PUNSUBSCRIBE", None) => {
                self.subscribe(&name, &args[1..])?
            }
            (_, None) => self.reply(&args, &[]),
        };
        out.extend_from_slice(&reply);
        Ok(if name == "QUIT" { Step::Close } else { Step::Consumed(used) })
    }
}

fn check_kept(len: usize) -> Result<(), ProxyError> {
    if len < MAX_KEPT { Ok(()) } else { Err(ProxyError::Unsupported("too much queue state")) }
}

impl Connection {
    /// The reply to one command. `transaction` holds all commands of its `MULTI`.
    fn reply(&mut self, args: &[Vec<u8>], transaction: &[Command]) -> Vec<u8> {
        let name = word(args, 0);
        let key = args.get(1).map(Vec::as_slice).unwrap_or_default();
        let reply = match name.as_str() {
            "REPROIT.OP" | "AUTH" | "SELECT" | "READONLY" | "QUIT" => Some(ok()),
            "CLIENT" if CLIENT_SETUP.contains(&&*word(args, 1)) => Some(ok()),
            "CLIENT" if word(args, 1) == "ID" => Some(int(1)),
            "PING" if args.len() < 2 => Some(b"+PONG\r\n".to_vec()),
            "PING" | "ECHO" => Some(bulk(key)),
            "INFO" => Some(bulk(INFO)),
            "HELLO" => Some(self.hello(key)),
            "LPUSH" | "RPUSH" => {
                self.publish(&name);
                Some(int(args.len().saturating_sub(2)))
            }
            "PUBLISH" => {
                self.publish(&name);
                Some(int(0))
            }
            "XADD" => {
                self.publish(&name);
                Some(bulk(format!("{}-0", self.next_id())))
            }
            // BullMQ writes its version and limits when it connects.
            "HSET" if key.ends_with(b":meta") => Some(int((args.len() - 2) / 2)),
            "SADD" if key.starts_with(b"_kombu.binding") => self.bind(key, &args[2..]),
            "SMEMBERS" => self.bound(key),
            // Celery asks for the size of a queue when it declares one, and drops the reply. It
            // asks for each priority at once, which no other reader of a size does.
            "LLEN" if transaction.iter().flatten().any(|a| a.ends_with(b"\x06\x169")) => {
                Some(int(0))
            }
            "SCRIPT" => self.script_command(args),
            "EVAL" => {
                self.learn(key);
                self.run(Script::of(key), args)
            }
            "EVALSHA" => {
                let known = lock(&self.queue.scripts).get(&word(args, 1).to_lowercase()).copied();
                let Some(script) = known else {
                    return b"-NOSCRIPT No matching script. Please use EVAL.\r\n".to_vec();
                };
                self.run(script, args)
            }
            _ => None,
        };
        reply.unwrap_or_else(|| {
            self.stats.add_divergent();
            self.hub.queue_read(&name);
            let name: String = name.chars().filter(char::is_ascii_graphic).take(32).collect();
            let why = "Replay has no queue server, and its stand-in only accepts new jobs.";
            format!("-ERR reproit: no reply to {name}. {why}\r\n").into_bytes()
        })
    }

    fn publish(&self, name: &str) {
        self.hub.replay(&Call::Redis { args: vec![Body::from_bytes(name.as_bytes())] });
    }

    fn next_id(&self) -> u64 {
        self.queue.ids.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn hello(&mut self, version: &[u8]) -> Vec<u8> {
        self.resp3 = version == b"3" || (version.is_empty() && self.resp3);
        let proto = if self.resp3 { 3 } else { 2 };
        let text = [("server", "redis"), ("version", "7.4.0"), ("mode", "standalone")];
        let mut fields: Vec<_> = text.iter().flat_map(|(k, v)| [bulk(k), bulk(v)]).collect();
        fields.extend([bulk("role"), bulk("master"), bulk("proto"), int(proto)]);
        fields.extend([bulk("id"), int(1), bulk("modules"), list('*', &[])]);
        if self.resp3 {
            return [format!("%{}\r\n", fields.len() / 2).into_bytes(), fields.concat()].concat();
        }
        list('*', &fields)
    }

    /// One confirmation for each channel. No message ever follows.
    fn subscribe(&mut self, name: &str, channels: &[Vec<u8>]) -> Result<Vec<u8>, ProxyError> {
        let leaves = name.contains("UNSUB");
        let all: Vec<_> = self.channels.iter().cloned().collect();
        let channels = if leaves && channels.is_empty() { all.as_slice() } else { channels };
        let (mut out, kind) = (Vec::new(), if self.resp3 { '>' } else { '*' });
        for channel in channels {
            if leaves {
                self.channels.remove(channel);
            } else {
                check_kept(self.channels.len())?;
                self.channels.insert(channel.clone());
            }
            let items = [bulk(name.to_lowercase()), bulk(channel), int(self.channels.len())];
            out.extend(list(kind, &items));
        }
        Ok(out)
    }

    fn bind(&self, exchange: &[u8], queues: &[Vec<u8>]) -> Option<Vec<u8>> {
        let mut bindings = lock(&self.queue.bindings);
        let kept: usize = bindings.values().map(BTreeSet::len).sum();
        check_kept(kept + queues.len()).ok()?;
        let bound = bindings.entry(exchange.to_vec()).or_default();
        Some(int(queues.iter().filter(|queue| bound.insert((*queue).clone())).count()))
    }

    /// The queues that this replay bound to an exchange. Another set has no known members.
    fn bound(&self, exchange: &[u8]) -> Option<Vec<u8>> {
        let bindings = lock(&self.queue.bindings);
        let queues: Vec<_> = bindings.get(exchange)?.iter().map(bulk).collect();
        Some(list(if self.resp3 { '~' } else { '*' }, &queues))
    }

    /// Keeps the kind of a script and gives its SHA-1.
    fn learn(&self, text: &[u8]) -> String {
        let sha = (self.queue.sha1)(text);
        let mut scripts = lock(&self.queue.scripts);
        if check_kept(scripts.len()).is_ok() {
            scripts.insert(sha.clone(), Script::of(text));
        }
        sha
    }

    fn script_command(&self, args: &[Vec<u8>]) -> Option<Vec<u8>> {
        match word(args, 1).as_str() {
            "LOAD" => Some(bulk(self.learn(args.get(2)?))),
            "EXISTS" => {
                let scripts = lock(&self.queue.scripts);
                let known =
                    |i| int(usize::from(scripts.contains_key(&word(args, i).to_lowercase())));
                Some(list('*', &(2..args.len()).map(known).collect::<Vec<_>>()))
            }
            _ => None,
        }
    }

    /// The reply of a `BullMQ` script: `EVAL <script> <key count> <keys> <arguments>`.
    fn run(&self, script: Option<Script>, args: &[Vec<u8>]) -> Option<Vec<u8>> {
        let keys: usize = std::str::from_utf8(args.get(2)?).ok()?.parse().ok()?;
        let values = args.get(keys.checked_add(3)?..)?;
        match script? {
            Script::AddJob => {
                let id = custom_id(values.first()?)?;
                self.publish("EVAL");
                Some(bulk(if id.is_empty() { self.next_id().to_string() } else { id }))
            }
            Script::AddScheduler => {
                let [next_ms, _, id, ..] = values else { return None };
                self.publish("EVAL");
                Some(list('*', &[bulk([b"repeat:", &id[..], b":", next_ms].concat()), int(0)]))
            }
            Script::ReleaseParent => Some(int(0)),
            // No job, no rate limit, and no delayed job.
            Script::NextJob => Some(list('*', &[int(0), int(0), int(0), int(0)])),
            Script::StalledJobs => Some(list('*', &[])),
        }
    }
}

/// The job ID that the app chose, or an empty text. It is the second item of the `MessagePack`
/// array that holds the arguments of the job, after the key prefix.
fn custom_id(packed: &[u8]) -> Option<String> {
    let ([0x90..=0x9f, items @ ..] | [0xdc, _, _, items @ ..]) = packed else { return None };
    let (_, rest) = text_item(items)?;
    text_item(rest).map(|(id, _)| id)
}

/// The first `MessagePack` item, which must be a text or nil, and the bytes after it.
fn text_item(bytes: &[u8]) -> Option<(String, &[u8])> {
    let (len, rest) = match bytes {
        [0xc0, rest @ ..] => return Some((String::new(), rest)),
        [first @ 0xa0..=0xbf, rest @ ..] => (usize::from(first - 0xa0), rest),
        [0xd9, len, rest @ ..] => (usize::from(*len), rest),
        [0xda, a, b, rest @ ..] => (usize::from(u16::from_be_bytes([*a, *b])), rest),
        _ => return None,
    };
    let (text, rest) = rest.split_at_checked(len)?;
    Some((String::from_utf8(text.to_vec()).ok()?, rest))
}
