//! The environment that `reproit` gives the app. See the table in docs/protocol.md.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Result, bail};

use reproit_record::{Call, CallKey, Capture, Origin, Protocol};

use crate::config::{EnvNames, Trace};
use crate::pairs;
use crate::urls::parse_dep;

// `postgresql://`, because SQLAlchemy 2 refuses `postgres://` and every other driver takes both.
const PG_FALLBACK: &str = "postgresql://reproit:reproit@127.0.0.1:1/reproit";
const REDIS_FALLBACK: &str = "redis://127.0.0.1:1";
const MYSQL_FALLBACK: &str = "mysql://reproit:reproit@127.0.0.1:1/reproit";
const MSSQL_FALLBACK: &str = "Server=127.0.0.1,1;Database=reproit;User Id=reproit;Password=reproit;Encrypt=False;TrustServerCertificate=True";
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
    pub mssql: Option<SocketAddr>,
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
    Replay {
        port_env: &'a str,
        port: u16,
        /// The backends that the capture or an answer calls.
        used: &'a [Protocol],
        /// The capture's `backend_env`: the variables that the recorded app got.
        recorded: Option<&'a BTreeMap<String, String>>,
        /// The database of the capture's MongoDB calls, for a capture with no `backend_env`.
        mongo_db: Option<&'a str>,
        /// The capture is an exported file, which names no variable of the recorded app.
        exported: bool,
    },
}

impl EnvMode<'_> {
    /// Replay gives a backend variable when the capture or an answer calls the backend, or the
    /// recorded app got the variable. With no `backend_env` in the capture, an `[env]` name that
    /// the user chose counts as explicit. An app that records with no URL for a backend must
    /// replay with none too, because it may switch the backend on when the variable is set. An
    /// app that connected at record time left calls (such as Redis `HELLO`) in the capture.
    /// An exported file cannot say what the recorded app got, and that app may need a variable
    /// to start. So each server that `value` of this machine names gets a proxy with no calls.
    fn wants(&self, dep: &Dep, value: Option<&str>) -> bool {
        match self {
            Self::Record { .. } => value.is_some(),
            Self::Replay { used, recorded, exported, .. } => {
                // An app that recorded a host and port pair, and no URL, gets no URL.
                let paired = recorded.is_some_and(|r| {
                    let same = |s| pairs::read_shape(s).and_then(|(p, _)| p) == Some(dep.protocol);
                    !r.contains_key(dep.name) && r.values().any(|shape| same(shape))
                });
                let given = || {
                    recorded.map_or_else(
                        || dep.name != dep.default || *exported && value.is_some_and(is_server),
                        |r| r.contains_key(dep.name),
                    )
                };
                !paired && (used.contains(&dep.protocol) || given())
            }
        }
    }

    /// The recorded scheme and path for `dep` in replay, so that the app opens the same database
    /// with a URL scheme that its driver accepts.
    fn shape(&self, dep: &Dep) -> Option<String> {
        let Self::Replay { recorded, mongo_db, .. } = self else { return None };
        match recorded {
            Some(recorded) => recorded.get(dep.name).cloned(),
            None if dep.protocol == Protocol::Mongo => {
                mongo_db.map(|db| format!("mongodb:///{db}"))
            }
            None => None,
        }
    }
}

/// One backend variable: its name, the default name, and where its proxy listens.
struct Dep<'a> {
    name: &'a str,
    default: &'a str,
    protocol: Protocol,
    addr: Option<SocketAddr>,
    fallback: &'static str,
}

/// `defaults` is `EnvNames::default()`, the names that the user did not choose.
fn deps<'a>(names: &'a EnvNames, defaults: &'a EnvNames, addrs: &Addrs) -> [Dep<'a>; 8] {
    let dep = |name: &'a String, default: &'a String, protocol, addr, fallback| Dep {
        name: name.as_str(),
        default: default.as_str(),
        protocol,
        addr,
        fallback,
    };
    let (n, d) = (names, defaults);
    [
        dep(&n.database, &d.database, Protocol::Postgres, addrs.postgres, PG_FALLBACK),
        dep(&n.redis, &d.redis, Protocol::Redis, addrs.redis, REDIS_FALLBACK),
        dep(&n.mysql, &d.mysql, Protocol::Mysql, addrs.mysql, MYSQL_FALLBACK),
        dep(&n.mssql, &d.mssql, Protocol::Mssql, addrs.mssql, MSSQL_FALLBACK),
        dep(&n.mongodb, &d.mongodb, Protocol::Mongo, addrs.mongodb, MONGO_FALLBACK),
        dep(&n.nats, &d.nats, Protocol::Nats, addrs.nats, NATS_FALLBACK),
        dep(&n.amqp, &d.amqp, Protocol::Amqp, addrs.amqp, AMQP_FALLBACK),
        dep(&n.kafka, &d.kafka, Protocol::Kafka, addrs.kafka, KAFKA_FALLBACK),
    ]
}

/// The environment changes for the app: variables to set and inherited variables to remove.
#[derive(Debug, Default)]
pub struct AppEnv {
    pub set: Vec<(String, String)>,
    /// Backend variables of the shell that replay must not pass on: the recorded app did not
    /// get them, and the real server they name must not see a replay.
    pub unset: Vec<String>,
}

/// The variables to set on the app. `inherited` reads the environment of `reproit`.
///
/// # Errors
/// A backend URL cannot be parsed. Replay uses its fallback for a bad inherited one.
pub fn app_env(
    mode: &EnvMode,
    addrs: &Addrs,
    names: &EnvNames,
    inherited: &dyn Fn(&str) -> Option<String>,
    ca_bundle: Option<&Path>,
) -> Result<AppEnv> {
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
    let mut out = AppEnv { set: env, unset: Vec::new() };
    let replay = matches!(mode, EnvMode::Replay { .. });
    // A replay URL needs each driver's format. Port 1 never answers.
    let defaults = EnvNames::default();
    for dep in deps(names, &defaults, addrs) {
        let Some(addr) = dep.addr else { continue };
        let value = inherited(dep.name);
        if !mode.wants(&dep, value.as_deref()) {
            // For an exported file, what is left here names no server, so it stays.
            let exported = matches!(mode, EnvMode::Replay { exported: true, .. });
            if replay && !exported && value.is_some() {
                out.unset.push(dep.name.to_owned());
            }
            continue;
        }
        out.set.push((dep.name.to_owned(), proxy_url(mode, &dep, value.as_deref(), addr)?));
        if dep.protocol == Protocol::Postgres {
            out.set.extend(postgres_env(inherited, ca_bundle.is_some()));
        }
    }
    Ok(out)
}

/// The URL of the proxy at `addr` for `dep`, in the format of `value`.
fn proxy_url(mode: &EnvMode, dep: &Dep, value: Option<&str>, addr: SocketAddr) -> Result<String> {
    let replay = matches!(mode, EnvMode::Replay { .. });
    // Replay needs only the format, so a URL that record cannot proxy must not stop it.
    let mut url = match parse_dep(dep.protocol, value.unwrap_or(dep.fallback)) {
        Err(_) if replay => parse_dep(dep.protocol, dep.fallback)?,
        url => url?,
    };
    if replay {
        url = url.without_mongo_login();
    }
    if let Some(shape) = mode.shape(dep) {
        url = url.with_shape(&shape);
    }
    Ok(url.app_url(addr))
}

/// False for an empty value, and for one that names a local file or memory, which the app needs
/// as it is.
fn is_server(value: &str) -> bool {
    !value.is_empty() && !["sqlite", "file:", "memory:"].iter().any(|s| value.starts_with(s))
}

/// Gives a proxy URL to each backend variable that a `.env` file holds and that `env` does not
/// set yet. A loader in the app would else take the live server from the file. `files` are the
/// entries of the `.env` files.
///
/// # Errors
/// A fallback URL cannot be parsed.
pub fn cover_files(
    env: &mut AppEnv,
    mode: &EnvMode,
    (addrs, names): (&Addrs, &EnvNames),
    files: &[(String, String)],
    inherited: &dyn Fn(&str) -> Option<String>,
    has_ca: bool,
) -> Result<()> {
    let defaults = EnvNames::default();
    for dep in deps(names, &defaults, addrs) {
        let Some(addr) = dep.addr else { continue };
        // pydantic-settings takes a name in any case.
        let found = files
            .iter()
            .find(|(name, value)| name.eq_ignore_ascii_case(dep.name) && is_server(value));
        let Some((_, value)) = found else { continue };
        if env.set.iter().any(|(name, _)| name == dep.name) {
            continue;
        }
        // The shell wins over the file, as in a loader. A reference to a variable is not a URL.
        let value = inherited(dep.name).unwrap_or_else(|| value.clone());
        let format = Some(value.as_str()).filter(|value| !value.contains('$'));
        env.set.push((dep.name.to_owned(), proxy_url(mode, &dep, format, addr)?));
        env.unset.retain(|name| name != dep.name);
        if dep.protocol == Protocol::Postgres {
            // A pair may have turned `PGSSLMODE` off already.
            let new = postgres_env(inherited, has_ca)
                .filter(|(name, _)| !env.set.iter().any(|(set, _)| set == name));
            let new: Vec<_> = new.collect();
            env.set.extend(new);
        }
    }
    Ok(())
}

/// The capture names its backend variables, and `[env]` can change after the record. Points each
/// one that has a value here and that nothing else took, so is not in `env`, at the proxy of its
/// scheme. A `.env` loader would take the real server back if replay only removed it. Returns the
/// variables that it set.
///
/// # Errors
/// The capture does not say which proxy takes a variable, so the app must not start.
pub fn cover_recorded(
    env: &mut AppEnv,
    mode: &EnvMode,
    (addrs, names): (&Addrs, &EnvNames),
    files: &[(String, String)],
    inherited: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>> {
    let EnvMode::Replay { recorded: Some(recorded), .. } = mode else { return Ok(Vec::new()) };
    let defaults = EnvNames::default();
    let mut set = Vec::new();
    for (name, shape) in recorded.iter().filter(|(name, _)| *name != pairs::MARKER) {
        let file = files.iter().find(|(n, v)| n.eq_ignore_ascii_case(name) && !v.is_empty());
        let value = inherited(name).filter(|value| !value.is_empty());
        let Some(value) = value.or_else(|| file.map(|(_, value)| value.clone())) else {
            continue;
        };
        // A variable of `[env]` or of a pair is in `set` or `unset` when it needs to be.
        let taken = env.set.iter().any(|(n, _)| n == name) || env.unset.contains(name);
        if taken || names.contains(name) || !is_server(&value) {
            continue;
        }
        let protocol = Capture::backend_shape(shape).and_then(|(scheme, _)| {
            let scheme = scheme.strip_prefix("jdbc:").unwrap_or(scheme);
            Some(match scheme.split('+').next()? {
                "postgres" | "postgresql" => Protocol::Postgres,
                "redis" | "rediss" => Protocol::Redis,
                "mysql" | "mariadb" => Protocol::Mysql,
                "mssql" | "sqlserver" => Protocol::Mssql,
                "mongodb" => Protocol::Mongo,
                "nats" => Protocol::Nats,
                "amqp" | "amqps" => Protocol::Amqp,
                "kafka" => Protocol::Kafka,
                _ => return None,
            })
        });
        let dep = deps(names, &defaults, addrs).into_iter().find(|d| Some(d.protocol) == protocol);
        let Some((dep, Some(addr))) = dep.map(|dep| (Dep { name, ..dep }, dep.addr)) else {
            // Only a Kafka value has no scheme.
            let key = if shape.is_empty() { "kafka" } else { "<backend>" };
            bail!(
                "replay does not start the app: the capture recorded ${name}, which [env] does \
                 not name now, and it has a value here. Restore the line in .reproit/config.toml: \
                 [env] {key} = \"{name}\""
            );
        };
        let format = Some(value.as_str()).filter(|value| !value.contains('$'));
        env.set.push((name.clone(), proxy_url(mode, &dep, format, addr)?));
        set.push(name.clone());
    }
    Ok(set)
}

/// `REPROIT_REDIS_PROXY`: the address of every Redis listener that takes the `REPROIT.OP` tag. The
/// SDK sends no tag to another server, so it is empty when no such listener runs.
#[must_use]
pub fn redis_proxy_env(proxies: [Option<SocketAddr>; 2]) -> (String, String) {
    let all: Vec<String> = proxies.iter().flatten().map(ToString::to_string).collect();
    ("REPROIT_REDIS_PROXY".to_owned(), all.join(","))
}

/// `REPROIT_POSTGRES_PROXY`: the address of the Postgres proxy, which takes a hold in a `CopyData`
/// message. An SDK sends that message to no other server. Empty when the proxy does not run.
#[must_use]
pub fn postgres_proxy_env(proxy: Option<SocketAddr>) -> (String, String) {
    let value = proxy.map(|proxy| proxy.to_string()).unwrap_or_default();
    ("REPROIT_POSTGRES_PROXY".to_owned(), value)
}

/// libpq variables that would break the leg from the app to the proxy.
pub(crate) fn postgres_env(
    inherited: &dyn Fn(&str) -> Option<String>,
    has_ca: bool,
) -> impl Iterator<Item = (String, String)> {
    // libpq must not claim that the server lacks channel binding: the server knows better and
    // ends the login (see `says_no_binding_offered` in the Postgres proxy).
    let binding = Some(("PGCHANNELBINDING", "disable"));
    // `verify-full` would refuse the certificate of the proxy. `disable` would also take TLS from
    // a second database that the app reaches directly, so it is only for a run with no CA.
    let mode = inherited("PGSSLMODE").filter(|mode| mode != "disable");
    let mode = mode.map(|_| ("PGSSLMODE", if has_ca { "prefer" } else { "disable" }));
    // libpq connects to `PGHOSTADDR`, whatever host the URL of the proxy names.
    let hostaddr = inherited("PGHOSTADDR").filter(|addr| !addr.is_empty());
    let hostaddr = hostaddr.map(|_| ("PGHOSTADDR", "127.0.0.1"));
    let all = binding.into_iter().chain(mode).chain(hostaddr);
    all.map(|(name, value)| (name.to_owned(), value.to_owned()))
}

/// The backend variables that record mode gives the app, as `Capture::backend_env` keeps them.
///
/// # Errors
/// An inherited URL cannot be parsed.
pub fn backend_env(
    addrs: &Addrs,
    names: &EnvNames,
    inherited: &dyn Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>> {
    let (mut out, defaults) = (BTreeMap::new(), EnvNames::default());
    for dep in deps(names, &defaults, addrs).into_iter().filter(|dep| dep.addr.is_some()) {
        if let Some(value) = inherited(dep.name) {
            out.insert(dep.name.to_owned(), parse_dep(dep.protocol, &value)?.shape());
        }
    }
    Ok(out)
}

/// The database of the first MongoDB call outside `admin`, where drivers send `hello`.
#[must_use]
pub fn mongo_db(capture: &Capture) -> Option<String> {
    let mut calls = capture.effects.iter().chain(&capture.boot).chain(&capture.support);
    calls.find_map(|e| match &e.call {
        Call::Mongo { db, .. } if db != "admin" => Some(db.clone()),
        _ => None,
    })
}

/// The protocols that a replay can call: those of the capture's calls and of every answer key,
/// since a fix may add a call that only an answer supplies. An authored spec starts with no
/// calls and no record run says which backends the app reads, so it gets them all.
#[must_use]
pub fn used_protocols(capture: &Capture, answers: &[CallKey]) -> Vec<Protocol> {
    if capture.origin == Origin::Authored {
        return Protocol::ALL.to_vec();
    }
    calls_of(capture, answers)
}

/// The protocols of the capture's calls and of every answer key.
#[must_use]
pub fn calls_of(capture: &Capture, answers: &[CallKey]) -> Vec<Protocol> {
    let calls = capture.boot.iter().chain(&capture.effects).chain(&capture.support);
    let mut used: Vec<Protocol> = calls.map(|e| e.call.protocol()).collect();
    used.extend(answers.iter().chain(capture.answers.keys()).map(CallKey::protocol));
    used.sort_unstable();
    used.dedup();
    used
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

/// The trace and job variables of docs/protocol.md, "Environment given to the app".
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
