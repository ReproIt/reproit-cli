//! Binds the control server and the wire proxies and runs them as tasks.

use std::sync::Arc;

use anyhow::{Context, Result};
use reproit_engine::{Control, serve_control};
use reproit_proxy::{
    AmqpProxy, Ca, HttpMode, HttpProxy, HttpUpstreamTls, Hub, KafkaProxy, Mode, MongoProxy,
    MssqlProxy, MysqlProxy, NatsProxy, PostgresProxy, RedisProxy, Route, Stats, WireProxy, serve,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::appenv::Addrs;

/// What to start. A database, cache, or broker proxy with no entry does not run.
pub struct Spec<'a> {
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
}

pub struct Running {
    pub addrs: Addrs,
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
    TcpListener::bind(addr).await.with_context(|| format!("cannot listen for {name} on {addr}"))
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
        stats: Vec::new(),
        tasks: vec![tokio::spawn(async move {
            if let Err(err) = serve_control(control_listener, control).await {
                eprintln!("reproit: control server stopped: {err}");
            }
        })],
    };
    let http = HttpProxy {
        mode: spec.http_mode,
        ca: spec.ca,
        routes: spec.routes,
        upstream_tls: spec.upstream_tls,
    };
    running.add("http", http_listener, http, &hub);
    if let Some((addr, mode)) = spec.postgres {
        let listener = bind("postgres", addr).await?;
        running.addrs.postgres = Some(listener.local_addr()?);
        running.add("postgres", listener, PostgresProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.redis {
        let listener = bind("redis", addr).await?;
        running.addrs.redis = Some(listener.local_addr()?);
        running.add("redis", listener, RedisProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mysql {
        let listener = bind("mysql", addr).await?;
        running.addrs.mysql = Some(listener.local_addr()?);
        running.add("mysql", listener, MysqlProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mssql {
        let listener = bind("mssql", addr).await?;
        running.addrs.mssql = Some(listener.local_addr()?);
        running.add("mssql", listener, MssqlProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.mongodb {
        let listener = bind("mongodb", addr).await?;
        running.addrs.mongodb = Some(listener.local_addr()?);
        running.add("mongodb", listener, MongoProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.nats {
        let listener = bind("nats", addr).await?;
        running.addrs.nats = Some(listener.local_addr()?);
        running.add("nats", listener, NatsProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.amqp {
        let listener = bind("amqp", addr).await?;
        running.addrs.amqp = Some(listener.local_addr()?);
        running.add("amqp", listener, AmqpProxy { mode }, &hub);
    }
    if let Some((addr, mode)) = spec.kafka {
        let listener = bind("kafka", addr).await?;
        running.addrs.kafka = Some(listener.local_addr()?);
        running.add("kafka", listener, KafkaProxy { mode }, &hub);
    }
    Ok(running)
}

impl Running {
    fn add<P: WireProxy>(
        &mut self,
        name: &'static str,
        listener: TcpListener,
        proxy: P,
        hub: &Arc<dyn Hub>,
    ) {
        let stats = Arc::new(Stats::default());
        let (proxy, hub, task_stats) = (Arc::new(proxy), Arc::clone(hub), Arc::clone(&stats));
        self.tasks.push(tokio::spawn(async move {
            if let Err(err) = serve(listener, proxy, hub, task_stats).await {
                eprintln!("reproit: {name} proxy stopped: {err}");
            }
        }));
        self.stats.push((name, stats));
    }
}

/// Picks `count` distinct free loopback ports by keeping all listeners bound until read.
///
/// # Errors
/// Fewer than `count` loopback ports are free.
pub fn free_ports(count: usize) -> Result<Vec<u16>> {
    let held: Vec<_> = (0..count)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").context("no free loopback port"))
        .collect::<Result<_>>()?;
    held.iter().map(|l| Ok(l.local_addr()?.port())).collect()
}
