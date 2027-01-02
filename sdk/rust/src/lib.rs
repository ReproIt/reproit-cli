//! Repro It shim for Rust: add [`ReproitLayer`] to an axum or tower stack. The op lives in a
//! task-local, so work moved to `tokio::spawn` or `spawn_blocking` leaves the op. With the `edge` feature, the `edge`
//! module records in process for Cloudflare Workers (wasm32), with no `reproit proxy`.

#[cfg(not(target_arch = "wasm32"))]
mod breaker;
#[cfg(not(target_arch = "wasm32"))]
mod client;
#[cfg(not(target_arch = "wasm32"))]
mod job;
#[cfg(not(target_arch = "wasm32"))]
mod layer;
#[cfg(not(target_arch = "wasm32"))]
mod op;
#[cfg(not(target_arch = "wasm32"))]
mod request_body;
#[cfg(not(target_arch = "wasm32"))]
mod response_body;
#[cfg(any(not(target_arch = "wasm32"), feature = "edge"))]
mod snapshot;

#[cfg(feature = "edge")]
pub mod edge;

#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(not(target_arch = "wasm32"))]
pub use job::{Job, JobMeta, assert, capture_now, job, run_op, unreachable};
#[cfg(not(target_arch = "wasm32"))]
pub use layer::{OutboundLayer, OutboundService, ReproitLayer, ReproitService};
#[cfg(not(target_arch = "wasm32"))]
pub use op::Mode;
#[cfg(not(target_arch = "wasm32"))]
use op::Op;

pub const OP_HEADER: &str = "x-reproit-op";
pub const TRACE_HEADER: &str = "x-reproit-trace";
pub const PARENT_HEADER: &str = "x-reproit-parent";

#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn op_header() -> Option<(&'static str, String)> {
    Op::with(|op| (OP_HEADER, op.id.clone()))
}

/// The headers for an outbound HTTP call to `uri` inside an op: `x-reproit-op` always, and
/// `x-reproit-trace` and `x-reproit-parent` only when the host is in `REPROIT_INTERNAL_HOSTS`.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn outbound_headers(uri: &http::Uri) -> Vec<(&'static str, String)> {
    static HOSTS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let hosts = HOSTS.get_or_init(|| std::env::var("REPROIT_INTERNAL_HOSTS").unwrap_or_default());
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    // An entry without a port matches every port. An IPv6 host keeps its brackets.
    let host = uri.host().map(str::to_ascii_lowercase);
    let entries = || hosts.split(',').map(|e| e.trim().to_ascii_lowercase());
    let internal = host.is_some_and(|h| entries().any(|e| e == h || e == format!("{h}:{port}")));
    let headers = Op::with(|op| {
        let trace = [(TRACE_HEADER, op.trace.clone()), (PARENT_HEADER, op.id.clone())];
        let mut out = vec![(OP_HEADER, op.id.clone())];
        out.extend(trace.into_iter().filter(|_| internal));
        out
    });
    headers.unwrap_or_default()
}

/// `/*reproit:<op>*/ <sql>` inside an op, and `sql` unchanged outside.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn tag_sql(sql: &str) -> String {
    op_header().map_or_else(|| sql.to_owned(), |(_, id)| format!("/*reproit:{id}*/ {sql}"))
}

/// The statement for the checkout hook of a Postgres pool: `/*reproit:hold=<op>*/`. The proxy then
/// gives each later statement of the connection to this op, so an ORM that writes its own SQL (such
/// as `SeaORM` or Diesel) needs no tag. Outside an op it is the statement that ends a hold. `None`
/// until the process has held a connection, so without `reproit` the hook sends nothing. The server
/// sees a query with no statement. Run it in the task of the request, for example in
/// `before_acquire` and `after_connect` of `sqlx`.
///
/// With `tokio-postgres`, send the hold in one round trip with the next statement, on a
/// connection that the op has for itself. The statement stays prepared for all ops:
///
/// ```ignore
/// let hold = reproit::hold_sql().unwrap_or_default();
/// let params: [&(dyn ToSql + Sync); 1] = [&id];
/// let (sent, row) = tokio::join!(
///     biased; // The hold must be the first on the wire.
///     client.batch_execute(&hold),
///     client.query_one(&statement, &params),
/// );
/// ```
///
/// `tokio-postgres` queues each message at the first poll of its future, and `biased;` (tokio
/// 1.46 or later) makes `join!` poll in the order that you write. In the other order, the
/// statement goes to the op that had the connection before.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn hold_sql() -> Option<String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static HELD: AtomicBool = AtomicBool::new(false);
    if let Some((_, id)) = op_header() {
        HELD.store(true, Ordering::Relaxed);
        return Some(format!("/*reproit:hold={id}*/"));
    }
    HELD.load(Ordering::Relaxed).then(|| "/*reproit:hold=*/".to_owned())
}

#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn env(name: &str) -> Option<String> {
    let real = || std::env::var(name).ok();
    Op::with(|op| op.state().env(name, real)).unwrap_or_else(real)
}

#[derive(Debug)]
pub enum AuthError<E> {
    Verify(E),
    Replay(String),
}

impl<E: std::fmt::Display> std::fmt::Display for AuthError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Verify(e) => e.fmt(f),
            Self::Replay(m) => m.fmt(f),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for AuthError<E> {}

/// Records the claims, never the token. Replay never calls `verify`, so an expired token replays.
/// # Errors
/// `Verify` from `verify`, or `Replay` when the recorded check failed or ran out.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_auth<T: serde::Serialize + serde::de::DeserializeOwned, E>(
    token: &str,
    verify: impl FnOnce(&str) -> Result<T, E>,
) -> Result<T, AuthError<E>> {
    if let Some(Some(claims)) = Op::with(|op| op.state().replay_auth()) {
        let replayed = Some(claims)
            .filter(|c| !c.is_null())
            .and_then(|c| snapshot::guarded(|| serde_json::from_value(c).ok()).flatten());
        return replayed.ok_or(AuthError::Replay("the recorded auth verification failed".into()));
    }
    let result = verify(token).map_err(AuthError::Verify);
    // A null record makes replay fail closed.
    let claims = result.as_ref().ok().and_then(|claims| {
        snapshot::snapshot(claims).map_err(|why| snapshot::warn("the auth claims", &why)).ok()
    });
    Op::with(|op| op.state().seen.auth.push_back(claims.unwrap_or_default()));
    result
}

/// The longest name of a recorded value, in bytes. The engine refuses a capture with a longer one.
#[cfg(not(target_arch = "wasm32"))]
const MAX_VALUE_NAME_BYTES: usize = 256;

/// Records what `f` reads from in-memory state, such as a cache or a feature-flag map, so that a
/// replay in a fresh process gets the same value. Replay returns the next value recorded under
/// `name` without calling `f`. With no value left, or one that no longer fits `T`, it calls `f`,
/// so a fix that adds a read still runs. Outside an op it only calls `f`. A name that is empty,
/// over 256 bytes, or holds a control character is never recorded.
///
/// A value whose `Serialize` fails or panics, or that is nested deeper than 100 levels, is not
/// recorded, and the app gets it unchanged. Replay then calls `f` for it and marks the replay, so
/// that it cannot report a fix. With `panic = "abort"` a panic ends the process.
#[cfg(not(target_arch = "wasm32"))]
pub fn record_value<T: serde::Serialize + serde::de::DeserializeOwned>(
    name: &str,
    f: impl FnOnce() -> T,
) -> T {
    // The lock is not held while `f` runs, because `f` may read other recorded state.
    let Some(replay) = Op::with(|op| op.state().is_replay()) else { return f() };
    if replay {
        let next = Op::with(|op| op.state().next_value(name)).flatten();
        if let Some(why) = next.as_ref().and_then(snapshot::unrecorded) {
            let why = format!(
                "the value {name:?} was not recorded, because {why}. Replay read it live, so \
                 this replay cannot show a fix. Give it with --value"
            );
            eprintln!("reproit: {why}.");
            Op::with(|op| {
                op.state().unrecorded.get_or_insert(why);
            });
            return f();
        }
        let fits = |v| snapshot::guarded(|| serde_json::from_value(v).ok()).flatten();
        return next.and_then(fits).unwrap_or_else(f);
    }
    let value = f();
    let valid = !name.is_empty()
        && name.len() <= MAX_VALUE_NAME_BYTES
        && !name.chars().any(char::is_control);
    if valid {
        // The marker keeps the later reads of this name in order.
        let json = snapshot::snapshot(&value).unwrap_or_else(|why| {
            snapshot::warn(&format!("the value {name:?}"), &why);
            snapshot::marker(&why)
        });
        Op::with(|op| op.state().seen.values.entry(name.to_owned()).or_default().push_back(json));
    }
    value
}

#[cfg(not(target_arch = "wasm32"))]
pub mod time {
    use super::{Duration, Op, SystemTime, UNIX_EPOCH};

    #[must_use]
    pub fn now() -> SystemTime {
        let real = || {
            let since = SystemTime::now().duration_since(UNIX_EPOCH);
            since.map_or(0.0, |d| d.as_secs_f64() * 1000.0)
        };
        Op::with(|op| op.state().clock(real)).map_or_else(SystemTime::now, |ms| {
            UNIX_EPOCH + Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default()
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub mod rand {
    use crate::op::{Op, real_f64};

    #[must_use]
    pub fn f64() -> f64 {
        Op::with(|op| op.state().rand(real_f64)).unwrap_or_else(real_f64)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub mod uuid {
    use crate::op::{Op, real_uuid};

    #[must_use]
    pub fn new_v4() -> String {
        Op::with(|op| op.state().uuid(real_uuid)).unwrap_or_else(real_uuid)
    }
}
