//! The environment that `reproit` gives the app. See the table in docs/protocol.md.

use std::net::SocketAddr;
use std::path::Path;

use anyhow::Result;

use reproit_record::{Capture, Protocol};

use crate::config::{EnvNames, Trace};
use crate::urls::parse_dep;

const PG_FALLBACK: &str = "postgres://reproit:reproit@127.0.0.1:1/reproit";
const REDIS_FALLBACK: &str = "redis://127.0.0.1:1";
const MYSQL_FALLBACK: &str = "mysql://reproit:reproit@127.0.0.1:1/reproit";
const MONGO_FALLBACK: &str = "mongodb://127.0.0.1:1/reproit";
const NATS_FALLBACK: &str = "nats://127.0.0.1:1";
const AMQP_FALLBACK: &str = "amqp://127.0.0.1:1";
const KAFKA_FALLBACK: &str = "127.0.0.1:1";

/// Where the engine and proxies listen. A proxy that is not running has no address.
#[derive(Clone, Copy, Debug)]
pub struct Addrs {
    pub control: SocketAddr,
    pub http: SocketAddr,
    pub postgres: Option<SocketAddr>,
    pub redis: Option<SocketAddr>,
    pub mysql: Option<SocketAddr>,
    pub mongodb: Option<SocketAddr>,
    pub nats: Option<SocketAddr>,
    pub amqp: Option<SocketAddr>,
    pub kafka: Option<SocketAddr>,
}

#[derive(Debug)]
pub enum EnvMode<'a> {
    Record {
        no_proxy: &'a str,
    },
    /// `used` are the backends that the capture or an answer calls. Only they get a fallback URL.
    Replay {
        port_env: &'a str,
        port: u16,
        used: &'a [Protocol],
    },
}

/// The variables to set on the app. `inherited` reads the environment of `reproit`.
///
/// # Errors
/// An inherited database or cache URL cannot be parsed.
pub fn app_env(
    mode: &EnvMode,
    addrs: &Addrs,
    names: &EnvNames,
    inherited: &dyn Fn(&str) -> Option<String>,
    ca_bundle: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    let proxy = format!("http://{}", addrs.http);
    let (mode_name, no_proxy) = match mode {
        EnvMode::Record { no_proxy } => ("record", *no_proxy),
        EnvMode::Replay { .. } => ("replay", ""),
    };
    let mut env: Vec<(String, String)> = vec![
        ("REPROIT_MODE".into(), mode_name.into()),
        ("REPROIT_CONTROL".into(), addrs.control.to_string()),
    ];
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.push((name.into(), proxy.clone()));
    }
    env.push(("NO_PROXY".into(), no_proxy.into()));
    env.push(("no_proxy".into(), no_proxy.into()));
    env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    if let Some(bundle) = ca_bundle {
        for name in ["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "REQUESTS_CA_BUNDLE"] {
            env.push((name.into(), bundle.display().to_string()));
        }
    }
    if let EnvMode::Replay { port_env, port, .. } = mode {
        env.push(((*port_env).into(), port.to_string()));
    }
    // A replay URL needs each driver's format. Port 1 never answers. An app that records with
    // no URL for a backend must replay with none too, because it may switch the backend on when
    // the variable is set. So a fallback goes only to a backend that the capture used or that
    // `[env]` names on purpose.
    let defaults = EnvNames::default();
    let deps = [
        (&names.database, &defaults.database, Protocol::Postgres, addrs.postgres, PG_FALLBACK),
        (&names.redis, &defaults.redis, Protocol::Redis, addrs.redis, REDIS_FALLBACK),
        (&names.mysql, &defaults.mysql, Protocol::Mysql, addrs.mysql, MYSQL_FALLBACK),
        (&names.mongodb, &defaults.mongodb, Protocol::Mongo, addrs.mongodb, MONGO_FALLBACK),
        (&names.nats, &defaults.nats, Protocol::Nats, addrs.nats, NATS_FALLBACK),
        (&names.amqp, &defaults.amqp, Protocol::Amqp, addrs.amqp, AMQP_FALLBACK),
        (&names.kafka, &defaults.kafka, Protocol::Kafka, addrs.kafka, KAFKA_FALLBACK),
    ];
    let (replay, used) = match mode {
        EnvMode::Replay { used, .. } => (true, *used),
        EnvMode::Record { .. } => (false, &[][..]),
    };
    for (name, default, protocol, addr, fallback) in deps {
        let Some(addr) = addr else { continue };
        let wanted = used.contains(&protocol) || name != default;
        let url = match inherited(name) {
            Some(url) if replay => parse_dep(protocol, &url)?.without_mongo_login(),
            Some(url) => parse_dep(protocol, &url)?,
            None if replay && wanted => parse_dep(protocol, fallback)?,
            None => continue,
        };
        env.push((name.clone(), url.app_url(addr)));
    }
    Ok(env)
}

/// The app command for a replay on `port`, so that the recorded command runs as written. `$name`
/// and `${name}` become `port` as in a shell (`$PORTS` is another variable). The number in
/// `--port N`, `-p N`, `--bind host:N`, `-b host:N`, and `--urls scheme://host:N` (also with
/// `=`) becomes `port`.
#[must_use]
pub fn replay_argv(argv: &[String], name: &str, port: u16) -> Vec<String> {
    let (port, bare) = (port.to_string(), format!("${name}"));
    let expand = |arg: &String| {
        let arg = arg.replace(&format!("${{{name}}}"), &port);
        let mut parts = arg.split(bare.as_str());
        let first = parts.next().unwrap_or_default().to_owned();
        parts.fold(first, |out, part| {
            let other = part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
            out + if other { &bare } else { &port } + part
        })
    };
    let mut out: Vec<String> = argv.iter().map(expand).collect();
    for i in 0..out.len() {
        let joined = out[i].split_once('=').filter(|(flag, _)| flag.starts_with("--"));
        if let Some((flag, new)) = joined.and_then(|(f, v)| Some((f, with_port(f, v, &port)?))) {
            out[i] = format!("{flag}={new}");
        } else if let Some(new) = out.get(i + 1).and_then(|v| with_port(&out[i], v, &port)) {
            out[i + 1] = new;
        }
    }
    out
}

/// `value` of `flag` with its port number set to `port`, or `None` when it has none to set.
fn with_port(flag: &str, value: &str, port: &str) -> Option<String> {
    let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    match flag {
        "--port" | "-p" => (!value.is_empty() && digits(value) == value.len()).then(|| port.into()),
        // One address only: `--urls "http://a:1;http://b:2"` cannot share one port.
        "--bind" | "-b" | "--urls" if !value.contains(';') => {
            let (head, tail) = value.rsplit_once(':')?;
            let end = digits(tail);
            (end > 0).then(|| format!("{head}:{port}{}", &tail[end..]))
        }
        _ => None,
    }
}

/// The trace and job variables of docs/protocol.md, "Traces, jobs, and forced captures".
/// `job` is the capture of a job replay.
#[must_use]
pub fn trace_env(trace: &Trace, job: Option<&Capture>) -> Vec<(String, String)> {
    let mut env = vec![("REPROIT_INTERNAL_HOSTS".to_owned(), trace.internal_hosts.join(","))];
    if let Some(name) = job.and_then(Capture::job_name) {
        env.push(("REPROIT_REPLAY_JOB".to_owned(), name.to_owned()));
        env.push((
            "REPROIT_REPLAY_OP".to_owned(),
            job.map(|c| c.op_id.to_string()).unwrap_or_default(),
        ));
    }
    env
}
