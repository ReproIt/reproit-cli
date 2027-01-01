//! Wire proxies. Each proxy reads one protocol from the app, and in record mode forwards every
//! call upstream and gives the engine each call with its reply through `Hub`. In replay mode a
//! proxy never opens an upstream socket: every reply comes from `Hub::replay`.
//!
//! `WireProxy` is the extension point for more protocols. Postgres, Redis, MySQL, SQL Server,
//! MongoDB, HTTP (HTTP/1.1 and HTTP/2 with gRPC), and the outbound publishes of NATS, AMQP 0-9-1,
//! and Kafka ship.

mod activity;
mod amqp;
mod amqp_assemble;
pub mod amqp_codec;
mod amqp_replay;
mod closing;
mod h2;
mod h2_record;
mod http;
mod http_codec;
mod http_hop;
mod http_io;
mod http_raw;
mod http_record;
mod hub;
mod kafka;
pub mod kafka_codec;
pub mod kafka_meta;
pub mod kafka_produce;
mod kafka_split;
mod mongo;
pub mod mongo_bson;
mod mongo_primary;
pub mod mongo_wire;
mod mssql;
pub mod mssql_answer;
pub mod mssql_codec;
mod mssql_prepared;
mod mssql_replay;
pub mod mssql_request;
mod mssql_tls;
pub mod mssql_tokens;
mod mssql_tx;
mod mysql;
mod mysql_answer;
mod mysql_codec;
mod mysql_replay;
mod nats;
mod nats_codec;
mod pg;
mod pg_codec;
mod pg_columns;
mod pg_replay;
mod pg_trip;
mod pg_tx;
mod pump;
mod queue;
mod reader;
mod redis;
mod redis_fit;
mod redis_hello;
mod redis_local;
mod redis_tag;
mod resp;
mod session;
mod session_prisma;
mod session_set;
mod session_tables;
mod sql_scan;
mod tls;
mod tls_trust;
mod tx_control;
mod upstream;

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::Protocol;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

pub(crate) use upstream::{connect_server, connect_upstream, handshake};

pub use activity::{set_idle_timeout_ms, set_upstream_timeout_ms};
pub use amqp::AmqpProxy;
pub use closing::LateReset;
pub use h2::{Start, sniff_start};
pub use http::{HttpMode, HttpProxy};
pub use http_codec::{
    BodyKind, RequestHead, ResponseHead, clean_headers, decode_chunked, encode_request,
    encode_response, header, parse_request_head, parse_response_head, request_body_kind,
    response_body_kind,
};
pub use http_hop::Route;
pub use hub::{Attribution, Hub, Replayed};
pub use kafka::KafkaProxy;
pub use mongo::MongoProxy;
pub use mongo_primary::{MongoRole, mongo_primary};
pub use mssql::MssqlProxy;
pub use mysql::MysqlProxy;
pub use mysql_codec::{
    Command, Packet, ReplyCut, Statement, encode_packet, execute_params, mysql_command,
    mysql_packet, placeholder_count, rewrite_greeting, strip_tag,
};
pub use nats::NatsProxy;
pub use nats_codec::{
    ClientFrame, Delivery, Publish, ServerFrame, encode_delivery, no_responders, parse_client,
    parse_headers, parse_server, subject_matches,
};
pub use pg::PostgresProxy;
pub use pg_codec::{
    Backend, FrontendMsg, PgFrame, Startup, encode_msg, error_response, parse_frontend, pg_frame,
    startup_frame, strip_sql_tag,
};
pub use pg_trip::{Trip, TripCall};
pub use pg_tx::TxStatement;
pub use queue::QueueProxy;
pub use redis::RedisProxy;
pub use resp::{ReplyFrame, encode_value, parse_command, reply_frame};
pub use session::{MSSQL_JDBC_PING, is_session_sql};
pub use session_set::{SessionSet, schema_answer, session_set};
pub use tls::{Ca, GeneratedCa, HttpUpstreamTls, LoopbackTls, UpstreamTls};
pub use tx_control::{TxControl, sets_next_transaction, sets_tx_defaults, starts_read_only};

/// The largest frame, message, or body a proxy handles. Record mode relays bigger ones without
/// recording them. Replay mode refuses them.
pub const MAX_FRAME_BYTES: usize = reproit_record::Limits::DEFAULT.max_body_bytes;

/// Counters that the engine reports, for example `upstream_sockets` in a replay result.
#[derive(Debug, Default)]
pub struct Stats {
    upstream_connects: AtomicU64,
    fail_open: AtomicU64,
    calls: AtomicU64,
    divergent_replies: AtomicU64,
    last_overflow_warning: Mutex<Option<Instant>>,
    last_stop_warning: Mutex<Option<Instant>>,
    last_batch_warning: Mutex<Option<Instant>>,
    guessed_unbound: AtomicU64,
    last_connect_warning: Mutex<Option<Instant>>,
    rejected_ca: AtomicU64,
    last_ca_warning: Mutex<Option<Instant>>,
    /// The proxy name and the variable that holds its URL, for the connect warning. Without a
    /// name there is no warning: the caller reports the error itself.
    source: Option<(&'static str, Option<String>)>,
}

/// The least time between two warnings of one kind. The engine's capture-write warnings use the
/// same interval, but its throttle lives in a crate that depends on this one.
const OVERFLOW_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// True when the last warning is old enough, and then notes this one.
fn warning_due(last: &Mutex<Option<Instant>>) -> bool {
    let (mut last, now) = (lock(last), Instant::now());
    let due = last.is_none_or(|at| now.saturating_duration_since(at) >= OVERFLOW_WARN_INTERVAL);
    if due {
        *last = Some(now);
    }
    due
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct StatsSnapshot {
    pub upstream_connects: u64,
    pub fail_open: u64,
    pub calls: u64,
    pub divergent_replies: u64,
    /// Replay: prepared statements whose parameter types replay guessed (the client declared
    /// none) and that the app never bound. The driver can refuse to encode an argument for the
    /// guessed type, so a failure of the request can come from the guess.
    pub guessed_unbound: u64,
    /// HTTPS connections that the app ended because it does not trust the CA of the proxy.
    pub rejected_ca: u64,
}

impl Stats {
    /// The stats of the proxy `name`, whose upstream URL is in the variable `env`.
    #[must_use]
    pub fn named(name: &'static str, env: Option<String>) -> Self {
        Self { source: Some((name, env)), ..Self::default() }
    }

    #[must_use]
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            upstream_connects: self.upstream_connects.load(Ordering::Relaxed),
            fail_open: self.fail_open.load(Ordering::Relaxed),
            calls: self.calls.load(Ordering::Relaxed),
            divergent_replies: self.divergent_replies.load(Ordering::Relaxed),
            guessed_unbound: self.guessed_unbound.load(Ordering::Relaxed),
            rejected_ca: self.rejected_ca.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn add_fail_open(&self) {
        self.fail_open.fetch_add(1, Ordering::Relaxed);
    }

    /// Prints one stderr line, at most once per `OVERFLOW_WARN_INTERVAL`, when a connection
    /// arrives over the cap. `fail_open` counts the connections that were relayed.
    pub(crate) fn warn_overflow(&self, cap: usize) {
        if !warning_due(&self.last_overflow_warning) {
            return;
        }
        let relayed = self.fail_open.load(Ordering::Relaxed);
        eprintln!(
            "reproit: over {cap} open connections, so new ones are relayed without recording \
             ({relayed} relayed so far, see fail_open in the stats)"
        );
    }

    /// Prints one stderr line, rate limited, when a connection stops being recorded. `why`
    /// names the kind of failure and holds no payload bytes.
    pub(crate) fn warn_stopped(&self, protocol: Protocol, why: &str) {
        if warning_due(&self.last_stop_warning) {
            eprintln!(
                "reproit: {protocol:?}: stopped recording a connection ({why}). Captures of \
                 requests that run while the app uses it are dropped"
            );
        }
    }

    /// Prints one stderr line, rate limited, when records of one batch cannot go to the
    /// operation that sent them. `why` holds no payload bytes.
    pub(crate) fn warn_batch(&self, why: &str) {
        if warning_due(&self.last_batch_warning) {
            eprintln!("reproit: Kafka: {why}. See the dropped counters in the stats");
        }
    }

    /// Counts an app that refused the certificate for `host`, and prints one stderr line, rate
    /// limited. The app sees only a TLS error, and the call is in no capture.
    pub(crate) fn warn_rejected_ca(&self, host: &str) {
        self.rejected_ca.fetch_add(1, Ordering::Relaxed);
        if warning_due(&self.last_ca_warning) {
            eprintln!(
                "reproit: the app does not trust the proxy CA, so its HTTPS call to {host} \
                 failed. Make the HTTP client trust the file in SSL_CERT_FILE. See \
                 docs/security.md#https-interception"
            );
        }
    }

    pub(crate) fn add_call(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_divergent(&self) {
        self.divergent_replies.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a statement with guessed parameter types (`true`) or its first Bind (`false`).
    pub(crate) fn guessed(&self, open: bool) {
        if open {
            self.guessed_unbound.fetch_add(1, Ordering::Relaxed);
        } else {
            self.guessed_unbound.fetch_sub(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn add_upstream_connect(&self) {
        self.upstream_connects.fetch_add(1, Ordering::Relaxed);
    }
}

/// Locks `mutex`. A panic in another task leaves plain counters and queues, which stay usable,
/// so a poisoned lock is not an error.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A byte stream to the app or to a real server: plain TCP or TLS.
pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Clone, Debug)]
pub enum Mode {
    Record {
        /// `host:port` of the real server.
        upstream: String,
        /// TLS to the real server, when its URL asks for it. The app side stays plaintext on
        /// loopback, except for a Postgres app that asks for TLS.
        tls: Option<Arc<UpstreamTls>>,
    },
    Replay,
}

pub trait WireProxy: Send + Sync + 'static {
    /// Connections recorded at once. `serve` hands a connection over the cap to `overflow`.
    const MAX_CONNECTIONS: usize = tokio::sync::Semaphore::MAX_PERMITS;
    /// Connections `overflow` serves at once. Over this, `serve` closes the connection, so
    /// memory stays bounded.
    const MAX_OVERFLOW: usize = 0;
    fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> impl Future<Output = std::io::Result<()>> + Send;

    /// Serves a connection over `MAX_CONNECTIONS` without recording it, so the app's call
    /// still works. The default closes it, which a proxy with `MAX_OVERFLOW` of 0 never reaches.
    fn overflow(
        self: Arc<Self>,
        client: TcpStream,
        _hub: Arc<dyn Hub>,
        _stats: Arc<Stats>,
    ) -> impl Future<Output = std::io::Result<()>> + Send {
        drop(client);
        async { Ok(()) }
    }
}

/// Accept loop: one spawned task per connection. A connection error never stops the loop.
///
/// # Errors
/// Never in practice: accept errors (for example too many open files) are retried after a pause.
pub async fn serve<P: WireProxy>(
    listener: TcpListener,
    proxy: Arc<P>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(P::MAX_CONNECTIONS));
    let spill = Arc::new(tokio::sync::Semaphore::new(P::MAX_OVERFLOW));
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                // Small frames go out at once. Latency matters more than packet count here.
                let _ = client.set_nodelay(true);
                let (hub, stats) = (Arc::clone(&hub), Arc::clone(&stats));
                // A broken connection concerns that connection only.
                if let Ok(slot) = Arc::clone(&slots).try_acquire_owned() {
                    let closing = hub.many_connections().then(|| LateReset::of(&client));
                    let task = Arc::clone(&proxy).handle(client, hub, stats);
                    tokio::spawn(async move {
                        let _ = task.await;
                        if let Some(closing) = closing {
                            closing.finish().await;
                        }
                        drop(slot);
                    });
                } else {
                    // Fail open: a busy app keeps working and only loses its captures.
                    stats.warn_overflow(P::MAX_CONNECTIONS);
                    let Ok(slot) = Arc::clone(&spill).try_acquire_owned() else { continue };
                    let task = Arc::clone(&proxy).overflow(client, hub, stats);
                    tokio::spawn(async move {
                        let _ = task.await;
                        drop(slot);
                    });
                }
            }
            // A pause so that a lasting accept error (no file descriptors) does not spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("malformed frame: {0}")]
    Malformed(&'static str),
    #[error("frame of {size} bytes is over the {MAX_FRAME_BYTES} byte limit")]
    TooLarge { size: usize },
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("certificate: {0}")]
    Cert(String),
    #[error("tls: {0}")]
    Tls(String),
    #[error("the upstream did not answer in time")]
    Timeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// What a frame parser returns: the frame and the bytes it used, `None` when the bytes do not
/// yet hold a complete frame, or an error when they are not valid.
pub type Parsed<T> = Result<Option<(T, usize)>, ProxyError>;

/// The op ID in broker message headers: the first `reproit-op` or `x-reproit-op` header (any
/// case) whose value is the op ID or the `/*reproit:<op>*/` text that `tagSql("")` gives.
pub(crate) fn header_op<'a>(
    headers: impl IntoIterator<Item = &'a (String, String)>,
) -> Option<reproit_record::OpId> {
    const NAMES: [&str; 2] = ["reproit-op", "x-reproit-op"];
    headers
        .into_iter()
        .filter(|(name, _)| NAMES.iter().any(|n| name.eq_ignore_ascii_case(n)))
        .find_map(|(_, value)| {
            let value = value.trim();
            let bare = value.strip_prefix("/*reproit:").and_then(|v| v.strip_suffix("*/"));
            reproit_record::OpId::try_from(bare.unwrap_or(value).to_owned()).ok()
        })
}

/// A size in decimal digits only. `str::parse` also takes a `+`, and a server that refuses it would
/// not have run the call that a capture then holds.
pub(crate) fn decimal(text: &str) -> Option<usize> {
    text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok())?
}

/// Checks a declared size against the frame limit.
pub(crate) fn check_size(size: usize) -> Result<(), ProxyError> {
    if size > MAX_FRAME_BYTES { Err(ProxyError::TooLarge { size }) } else { Ok(()) }
}
