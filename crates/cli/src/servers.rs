//! Binds the control server and the wire proxies and runs them as tasks.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use reproit_engine::{Control, script_sha1, serve_control};
use reproit_proxy::{
    AmqpProxy, Ca, HttpMode, HttpProxy, HttpUpstreamTls, Hub, KafkaProxy, LoopbackTls, Mode,
    MongoProxy, MssqlProxy, MysqlProxy, NatsProxy, PostgresProxy, QueueProxy, RedisProxy, Route,
    Stats, WireProxy, serve,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::appenv::Addrs;
use crate::config::{DIR, EnvNames};
use crate::queues::StandIns;

/// A free loopback port.
pub const ANY_PORT: &str = "127.0.0.1:0";

/// What to start. A database, cache, or broker proxy with no entry does not run.
pub struct Spec<'a> {
    /// The variables that a warning about an unreachable upstream names.
    pub env: &'a EnvNames,
    pub control: &'a str,
    pub http: &'a str,
    pub http_mode: HttpMode,
    pub ca: Option<Arc<Ca>>,
    /// Trace replay: the services whose calls go live to their local apps.
    pub routes: Arc<[Route]>,
    /// Extra trusted CAs for HTTPS upstreams of the HTTP proxy.
    pub upstream_tls: Option<Arc<HttpUpstreamTls>>,
    pub postgres: Option<(&'a str, Mode)>,
    pub redis: Option<(&'a str, Mode)>,
    pub mysql: Option<(&'a str, Mode)>,
    pub mssql: Option<(&'a str, Mode)>,
    pub mongodb: Option<(&'a str, Mode)>,
    pub nats: Option<(&'a str, Mode)>,
    pub amqp: Option<(&'a str, Mode)>,
    pub kafka: Option<(&'a str, Mode)>,
    /// Replay: what hears of the traffic to the stand-ins for the job queues of the app.
    pub queues: Option<Arc<dyn Hub>>,
}

pub struct Running {
    pub addrs: Addrs,
    pub stand_ins: Option<StandIns>,
    stats: Vec<(&'static str, Arc<Stats>)>,
    tasks: Vec<JoinHandle<()>>,
}

impl Running {
    /// Connections the proxies opened to real servers. Replay must keep this at zero.
    #[must_use]
    pub fn upstream_sockets(&self) -> u64 {
        self.stats.iter().map(|(_, s)| s.snapshot().upstream_connects).sum()
    }

    /// Prepared statements whose parameter types replay guessed and the app never bound.
    #[must_use]
    pub fn guessed_unbound(&self) -> u64 {
        self.stats.iter().map(|(_, s)| s.snapshot().guessed_unbound).sum()
    }

    /// `{"http": {...}, "postgres": {...}}` with one stats snapshot per proxy.
    #[must_use]
    pub fn stats_json(&self) -> Value {
        let snap = |s: &Stats| serde_json::to_value(s.snapshot()).unwrap_or(Value::Null);
        Value::Object(self.stats.iter().map(|(name, s)| ((*name).to_owned(), snap(s))).collect())
    }
}

impl Drop for Running {
    /// Every path out of a replay, error paths too, stops the proxies and the control server.
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn bind(name: &str, addr: &str) -> Result<TcpListener> {
    match TcpListener::bind(addr).await {
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => bail!(
            "{addr} is in use. Stop the other \"reproit proxy\", or change [proxy] {name} in \
             {DIR}/config.toml."
        ),
        other => other.with_context(|| format!("cannot listen for {name} on {addr}")),
    }
}

/// # Errors
/// A listener cannot bind.
pub async fn start(
    spec: Spec<'_>,
    hub: Arc<dyn Hub>,
    control: Arc<dyn Control>,
) -> Result<Running> {
    let control_listener = bind("control", spec.control).await?;
    let http_listener = bind("http", spec.http).await?;
    let mut running = Running {
        addrs: Addrs {
            control: control_listener.local_addr()?,
            http: http_listener.local_addr()?,
            postgres: None,
            redis: None,
            mysql: None,
            mssql: None,
            mongodb: None,
            nats: None,
            amqp: None,
            kafka: None,
        },
        stand_ins: None,
        stats: Vec::new(),
        tasks: vec![tokio::spawn(async move {
            if let Err(err) = serve_control(control_listener, control).await {
                eprintln!("reproit: control server stopped: {err}");
            }
        })],
    };
    let client_tls = spec.ca.clone().map(LoopbackTls::new);
    let http = HttpProxy {
        mode: spec.http_mode,
        ca: spec.ca,
        routes: spec.routes,
        upstream_tls: spec.upstream_tls,
    };
    running.add(("http", spec.env), http_listener, http, &hub);
    if let Some((addr, mode)) = spec.postgres {
        let listener = bind("postgres", addr).await?;
        running.addrs.postgres = Some(listener.local_addr()?);
        running.add(("postgres", spec.env), listener, PostgresProxy { mode, client_tls }, &hub);
    }
    if let Some((addr, mode)) = spec.redis {
        let listener = bind("redis", addr).await?;
        running.addrs.redis = Some(listener.local_addr()?);
        running.add(("redis", spec.env), listener, RedisProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mysql {
        let listener = bind("mysql", addr).await?;
        running.addrs.mysql = Some(listener.local_addr()?);
        running.add(("mysql", spec.env), listener, MysqlProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mssql {
        let listener = bind("mssql", addr).await?;
        running.addrs.mssql = Some(listener.local_addr()?);
        running.add(("mssql", spec.env), listener, MssqlProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mongodb {
        let listener = bind("mongodb", addr).await?;
        running.addrs.mongodb = Some(listener.local_addr()?);
        running.add(("mongodb", spec.env), listener, MongoProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.nats {
        let listener = bind("nats", addr).await?;
        running.addrs.nats = Some(listener.local_addr()?);
        running.add(("nats", spec.env), listener, NatsProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.amqp {
        let listener = bind("amqp", addr).await?;
        running.addrs.amqp = Some(listener.local_addr()?);
        running.add(("amqp", spec.env), listener, AmqpProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.kafka {
        let listener = bind("kafka", addr).await?;
        running.addrs.kafka = Some(listener.local_addr()?);
        running.add(("kafka", spec.env), listener, KafkaProxy { mode }, &hub);
    }
    if let Some(hub) = &spec.queues {
        let (redis, amqp) = (bind("queue", ANY_PORT).await?, bind("queue", ANY_PORT).await?);
        running.stand_ins = Some(StandIns { redis: redis.local_addr()?, amqp: amqp.local_addr()? });
        running.add(("queue", spec.env), redis, QueueProxy::new(script_sha1), hub);
        running.add(("queue_amqp", spec.env), amqp, AmqpProxy { mode: Mode::Replay }, hub);
    }
    Ok(running)
}

impl Running {
    fn add<P: WireProxy>(
        &mut self,
        (name, env): (&'static str, &EnvNames),
        listener: TcpListener,
        proxy: P,
        hub: &Arc<dyn Hub>,
    ) {
        let stats = Arc::new(Stats::named(name, env.of(name).map(str::to_owned)));
        let (proxy, hub, task_stats) = (Arc::new(proxy), Arc::clone(hub), Arc::clone(&stats));
        self.tasks.push(tokio::spawn(async move {
            if let Err(err) = serve(listener, proxy, hub, task_stats).await {
                eprintln!("reproit: {name} proxy stopped: {err}");
            }
        }));
        self.stats.push((name, stats));
    }
}

/// Ports for an app to bind later. They are below the OS ephemeral ranges (Linux 32768 and up,
/// macOS and Windows 49152 and up). A port that the OS gives for port 0 and that is closed again
/// can go to the next port 0 listener of any process, such as the proxy of another replay,
/// before the app binds it. That proxy then gets the app's requests.
const APP_PORTS: std::ops::Range<u16> = 20_000..32_768;
/// Random tries per port before the OS picks one.
const APP_PORT_TRIES: usize = 64;

/// Picks `count` distinct free loopback ports by keeping all listeners bound until read.
///
/// # Errors
/// Fewer than `count` loopback ports are free.
pub fn free_ports(count: usize) -> Result<Vec<u16>> {
    let held: Vec<_> = (0..count).map(|_| hold_port()).collect::<Result<_>>()?;
    held.iter().map(|l| Ok(l.local_addr()?.port())).collect()
}

/// A listener on a random free port of `APP_PORTS`, or on an OS port when that range is full.
fn hold_port() -> Result<std::net::TcpListener> {
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new();
    let span = u64::from(APP_PORTS.end - APP_PORTS.start);
    for attempt in 0..APP_PORT_TRIES {
        let offset = u16::try_from(random.hash_one(attempt) % span).unwrap_or(0);
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", APP_PORTS.start + offset)) {
            return Ok(listener);
        }
    }
    std::net::TcpListener::bind("127.0.0.1:0").context("no free loopback port")
}

#[cfg(test)]
mod tests {
    use super::{APP_PORTS, free_ports};

    /// A port from the ephemeral range can go to a proxy of another replay that binds port 0.
    /// That proxy then receives the app's requests.
    #[test]
    fn app_ports_are_distinct_and_below_the_ephemeral_ranges() {
        let ports = free_ports(8).unwrap();
        for port in &ports {
            assert!(APP_PORTS.contains(port), "{port}");
        }
        let mut unique = ports.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ports.len(), "{ports:?}");
    }
}
