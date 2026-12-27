//! The job queues of the app that no `[env]` name covers, such as `CELERY_BROKER_URL` and
//! `QUEUE_URL`. Record leaves them alone, because their traffic belongs to no request. Replay
//! must not reach them, so each URL points at a local stand-in, whatever its variable is called.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde::Serialize;

use crate::config::EnvNames;

/// Celery reads this variable before the broker in its code, so replay always sets it. A broker
/// that only the code names stays out of reach too.
const CELERY: &str = "CELERY_BROKER_URL";
/// Port 1 never answers.
const CLOSED: &str = "127.0.0.1:1";
/// The most queue variables that a capture keeps. It holds at most 32 with those of `[env]`.
const MAX_KEPT: usize = 16;
/// Ends the host of a URL, also of one inside JSON or quotes.
const HOST_END: &[char] = &['/', '?', '#', '"', '\'', ' ', '\n'];

/// Where the stand-ins listen.
#[derive(Clone, Copy, Debug)]
pub struct StandIns {
    pub redis: SocketAddr,
    pub amqp: SocketAddr,
}

/// The queue variables of a replayed app.
#[derive(Debug, Default)]
pub struct QueueEnv {
    pub set: Vec<(String, String)>,
    /// The variables that the app has in the shell or had when it was recorded.
    pub known: Vec<String>,
}

/// What the replayed code sent to the stand-ins, for the report.
#[derive(Clone, Debug, Serialize)]
pub struct QueueNote {
    pub messages: u64,
    pub variables: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Server {
    Redis,
    /// A Unix socket path has no host to replace.
    RedisSocket,
    Amqp,
    /// A broker with no stand-in. The app gets an address that refuses the connection.
    Other,
}

fn server(scheme: &str) -> Option<Server> {
    Some(match scheme {
        "redis" | "rediss" | "valkey" | "valkeys" => Server::Redis,
        "redis+socket" | "redis-socket" => Server::RedisSocket,
        "amqp" | "amqps" | "pyamqp" | "librabbitmq" => Server::Amqp,
        "sentinel" | "redis+sentinel" | "rediss+sentinel" | "redis+cluster" | "nats" | "kafka"
        | "confluentkafka" | "mqtt" | "mqtts" | "stomp" | "stomp+ssl" | "pulsar" | "pulsar+ssl"
        | "beanstalk" | "beanstalkd" | "qpid" | "gearman" => Server::Other,
        _ => return None,
    })
}

/// The start of each `scheme://` in `value`, and the end of its scheme.
fn schemes(value: &str) -> Vec<(usize, usize)> {
    let part = |c: char| c.is_ascii_alphanumeric() || "+.-".contains(c);
    let ends = value.match_indices("://").map(|(end, _)| end);
    ends.map(|end| (value[..end].trim_end_matches(part).len(), end)).collect()
}

/// `value` with each queue URL in it pointed at a stand-in, and true when one of them has none.
/// `None` when it holds no queue URL. A list of URLs, as Celery takes, keeps its form.
fn rewrite(value: &str, to: StandIns) -> Option<(String, bool)> {
    let schemes = schemes(value);
    let (mut out, mut at, mut found, mut closed) = (String::new(), 0, false, false);
    for (i, &(start, end)) in schemes.iter().enumerate() {
        let scheme = value[start..end].to_ascii_lowercase();
        let Some(server) = server(&scheme) else { continue };
        let next = schemes.get(i + 1).map_or(value.len(), |next| next.0);
        let whole = &value[end + 3..next];
        let url = if next < value.len() { whole.trim_end_matches([';', ',']) } else { whole };
        // The login goes too: a stand-in takes any, and an odd one could hide the real host.
        let tail = &url[url.find(HOST_END).unwrap_or(url.len())..];
        out.push_str(&value[at..start]);
        let local = match server {
            Server::Redis => format!("redis://{}{}", to.redis, plain(tail)),
            Server::RedisSocket => format!("redis://{}", to.redis),
            Server::Amqp => format!("amqp://{}{}", to.amqp, plain(tail)),
            Server::Other => format!("{scheme}://{CLOSED}{}", plain(tail)),
        };
        out.push_str(&local);
        (at, found, closed) = (end + 3 + url.len(), true, closed || server == Server::Other);
    }
    out.push_str(&value[at..]);
    found.then_some((out, closed))
}

/// The path and query of a URL without the options for TLS or for another host.
fn plain(tail: &str) -> String {
    let Some((path, rest)) = tail.split_once('?') else { return tail.to_owned() };
    let end = rest.find(['#', '"', '\'', ' ', '\n']).unwrap_or(rest.len());
    let keep = |pair: &&str| {
        let key = pair.split('=').next().unwrap_or_default().to_ascii_lowercase();
        !["ssl", "tls", "host", "socket", "unix"].iter().any(|bad| key.starts_with(bad))
    };
    let pairs: Vec<&str> = rest[..end].split('&').filter(keep).collect();
    let mark = if pairs.is_empty() { "" } else { "?" };
    format!("{path}{mark}{}{}", pairs.join("&"), &rest[end..])
}

/// The variables of this process. One that is not Unicode holds no URL.
pub fn shell() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// The queue variables for the app in replay. `recorded` is `Capture::backend_env`, which gives
/// the app its queue variables also on a machine that does not have them.
#[must_use]
pub fn replay_env(
    shell: impl Iterator<Item = (String, String)>,
    recorded: Option<&BTreeMap<String, String>>,
    names: &EnvNames,
    to: StandIns,
) -> QueueEnv {
    let mut vars = recorded.cloned().unwrap_or_default();
    vars.extend(shell);
    let no_celery = !vars.contains_key(CELERY) && !names.contains(CELERY);
    let mut env = QueueEnv::default();
    for (name, value) in vars.into_iter().filter(|(name, _)| !names.contains(name)) {
        let Some((value, closed)) = rewrite(&value, to) else { continue };
        if closed {
            eprintln!(
                "reproit: replay has no stand-in for the queue server in ${name}, so the app gets \
                 an address that refuses connections"
            );
        }
        env.known.push(name.clone());
        env.set.push((name, value));
    }
    if no_celery {
        env.set.push((CELERY.to_owned(), format!("amqp://{}//", to.amqp)));
    }
    env
}

/// ` (QUEUE_URL, ...)`, or nothing when only the code of the app names its queue.
#[must_use]
pub fn named(variables: &[String]) -> String {
    if variables.is_empty() { String::new() } else { format!(" ({})", variables.join(", ")) }
}

/// `backends` and the queue variables that record mode leaves alone, as `Capture::backend_env`
/// keeps them: the scheme and the path of the first URL.
#[must_use]
pub fn with_shapes(
    mut backends: BTreeMap<String, String>,
    shell: impl Iterator<Item = (String, String)>,
    names: &EnvNames,
) -> BTreeMap<String, String> {
    let shape = |(name, value): (String, String)| {
        let (scheme, rest) = value.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let server = server(&scheme).filter(|_| !names.contains(&name))?;
        let path = rest.find(HOST_END).map_or("", |at| &rest[at..]);
        let path = path.split(['?', '#', ';', ',']).next().unwrap_or_default();
        let path = path.strip_prefix('/').unwrap_or_default();
        // A capture refuses a path that might hold a login.
        let odd = path.contains([':', '@']) || path.contains(char::is_control) || path.len() > 256;
        let path = if odd || server == Server::RedisSocket { "" } else { path };
        (name.len() <= 256).then(|| (name, format!("{scheme}:///{path}")))
    };
    backends.extend(shell.filter_map(shape).take(MAX_KEPT));
    backends
}
