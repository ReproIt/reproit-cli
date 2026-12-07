//! The Repro It SDK for Rust web servers.
//!
//! Flow: `init!` chooses the mode and opens the startup operation. The app
//! makes every outside call through a hook (`sqlx`, `redis`, `http`, `time`,
//! `rand`, `env`, `crypto`, `spawn`), and `clippy.toml` from `reproit init`
//! bans the raw calls. `log::Layer` makes an error-level `tracing` event a
//! failure. `Layer` turns each request into an operation, and
//! `serve` ends startup and serves: on TCP in record mode, or the recorded
//! requests from the CLI in replay mode.
//!
//! ```ignore
//! #[tokio::main]
//! async fn main() {
//!     reproit::init!();
//!     let pool = reproit::sqlx::PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
//!     let app = axum::Router::new().route("/", get(handler)).layer(reproit::Layer::new());
//!     reproit::serve("0.0.0.0:8080", app).await?;
//! }
//! ```

mod function;
mod mode;

mod layer;

mod hooks;

pub use hooks::sqlx;
pub use hooks::task::spawn;
pub use hooks::{crypto, env, http, log, rand, redis, time};
pub use layer::{Layer, Listen, Serve, Service, serve};
pub use mode::{Mode, capturing, fail, init_with_revision, mode, shutdown};

/// Jobs: one queue message per operation.
pub mod job {
    pub use crate::hooks::task::{dispatch, envelope, register, spawn_worker};
}

/// `tokio::net` names.
pub mod net {
    pub use crate::layer::TcpListener;
}

/// UUIDs from recorded randomness.
pub mod uuid {
    pub use crate::hooks::rand::new_v4;
}

/// Starts the SDK with the git revision the build embedded. `reproit init`
/// adds a `build.rs` that sets `REPROIT_REVISION`. A build without it still
/// compiles: record mode then reads `REPROIT_REVISION` at start, and without a
/// valid revision it stays off and prints one warning.
#[macro_export]
macro_rules! init {
    () => {
        $crate::init_with_revision(option_env!("REPROIT_REVISION").unwrap_or(""))
    };
}

/// Each Rust block of the READMEs compiles as a doctest (decision 230).
/// `tests/readme.rs` checks that no block skips it.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
#[doc = include_str!("../../../examples/README.md")]
struct Readmes;
