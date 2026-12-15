//! Repro It shim for Rust: add [`ReproitLayer`] to an axum or tower stack. The op lives in a
//! task-local, so work moved to `tokio::spawn` leaves the op.

mod client;
mod layer;
mod op;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use layer::{OutboundLayer, OutboundService, ReproitLayer, ReproitService};
pub use op::Mode;
use op::Op;

pub const OP_HEADER: &str = "x-reproit-op";

/// Header name and value for outbound HTTP calls made inside an op.
#[must_use]
pub fn op_header() -> Option<(&'static str, String)> {
    Op::with(|op| (OP_HEADER, op.id.clone()))
}

/// `/*reproit:<op>*/ <sql>` inside an op, and `sql` unchanged outside.
#[must_use]
pub fn tag_sql(sql: &str) -> String {
    op_header().map_or_else(|| sql.to_owned(), |(_, id)| format!("/*reproit:{id}*/ {sql}"))
}

/// Reads an environment variable. Inside an op, replay serves the recorded value.
#[must_use]
pub fn env(name: &str) -> Option<String> {
    let real = || std::env::var(name).ok();
    Op::with(|op| op.state().env(name, real)).unwrap_or_else(real)
}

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

pub mod rand {
    use crate::op::{Op, real_f64};

    #[must_use]
    pub fn f64() -> f64 {
        Op::with(|op| op.state().rand(real_f64)).unwrap_or_else(real_f64)
    }
}

pub mod uuid {
    use crate::op::{Op, real_uuid};

    #[must_use]
    pub fn new_v4() -> String {
        Op::with(|op| op.state().uuid(real_uuid)).unwrap_or_else(real_uuid)
    }
}
