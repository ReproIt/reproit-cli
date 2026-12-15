//! Wire proxies. Each proxy reads one protocol from the app, and in record mode forwards every
//! call upstream and gives the engine each call with its reply through `Hub`. In replay mode a
//! proxy never opens an upstream socket: every reply comes from `Hub::replay`.
//!
//! `WireProxy` is the extension point for more protocols. Postgres, Redis, MySQL, MongoDB, and
//! HTTP ship.

mod http;
mod http_codec;
mod http_hop;
mod http_record;
mod hub;
mod mongo;
pub mod mongo_bson;
pub mod mongo_wire;
mod mysql;
mod mysql_answer;
mod mysql_codec;
mod mysql_replay;
mod pg;
mod pg_codec;
mod pg_replay;
mod pg_trip;
mod pump;
mod redis;
mod resp;
mod tls;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

pub use http::{HttpMode, HttpProxy};
pub use http_codec::{
    BodyKind, RequestHead, ResponseHead, clean_headers, decode_chunked, encode_request,
    encode_response, header, header_has, is_bodiless, parse_request_head, parse_response_head,
    request_body_kind, response_body_kind,
};
pub use http_hop::Route;
pub use hub::{Attribution, Hub, Replayed};
pub use mongo::MongoProxy;
pub use mysql::MysqlProxy;
pub use mysql_codec::{
    Command, Packet, ReplyCut, Statement, encode_packet, execute_params, mysql_command,
    mysql_packet, rewrite_greeting, strip_tag,
};
pub use pg::PostgresProxy;
pub use pg_codec::{
    Backend, FrontendMsg, PgFrame, Startup, encode_msg, error_response, last_ready_status,
    parse_frontend, pg_frame, startup_frame, strip_sql_tag,
};
pub use pg_replay::{AnswerRows, encode_answer_rows};
pub use pg_trip::{Trip, TripCall, placeholder_count};
pub use pump::{set_idle_timeout_ms, set_upstream_timeout_ms};
pub use redis::RedisProxy;
pub use resp::{ReplyFrame, encode_command, encode_value, parse_command, reply_frame};
pub use tls::{Ca, GeneratedCa, UpstreamTls};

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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct StatsSnapshot {
    pub upstream_connects: u64,
    pub fail_open: u64,
    pub calls: u64,
    pub divergent_replies: u64,
}

impl Stats {
    #[must_use]
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            upstream_connects: self.upstream_connects.load(Ordering::Relaxed),
            fail_open: self.fail_open.load(Ordering::Relaxed),
            calls: self.calls.load(Ordering::Relaxed),
            divergent_replies: self.divergent_replies.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn add_fail_open(&self) {
        self.fail_open.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_call(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_divergent(&self) {
        self.divergent_replies.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_upstream_connect(&self) {
        self.upstream_connects.fetch_add(1, Ordering::Relaxed);
    }
}

/// Opens a TCP connection to `addr` and counts it. Every upstream socket goes through here, so
/// `upstream_connects` is exact.
pub(crate) async fn connect_upstream(addr: &str, stats: &Stats) -> std::io::Result<TcpStream> {
    stats.add_upstream_connect();
    let stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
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
        /// loopback.
        tls: Option<Arc<UpstreamTls>>,
    },
    Replay,
}

pub trait WireProxy: Send + Sync + 'static {
    /// Connections served at once. `serve` closes one over the cap, so memory stays bounded.
    const MAX_CONNECTIONS: usize = tokio::sync::Semaphore::MAX_PERMITS;
    fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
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
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else { continue };
                // Small frames go out at once. Latency matters more than packet count here.
                let _ = client.set_nodelay(true);
                let task = Arc::clone(&proxy).handle(client, Arc::clone(&hub), Arc::clone(&stats));
                tokio::spawn(async move {
                    // A broken connection concerns that connection only.
                    let _ = task.await;
                    drop(slot);
                });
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

/// Checks a declared size against the frame limit.
pub(crate) fn check_size(size: usize) -> Result<(), ProxyError> {
    if size > MAX_FRAME_BYTES { Err(ProxyError::TooLarge { size }) } else { Ok(()) }
}
