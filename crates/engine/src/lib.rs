//! The Repro It engine. It runs the control server that shims talk to, turns failed operations
//! into sealed captures in record mode, and serves recorded replies to the proxies in replay
//! mode. The wire proxies reach it only through `reproit_proxy::Hub`.

mod cloud;
mod control;
mod dedup;
mod error;
mod matcher;
mod matcher_kafka;
mod matcher_tx;
mod notify;
mod portable;
mod queue;
mod quota;
mod recorder;
mod relay;
mod replayer;
mod s3;
mod sink;
mod store;
mod warn;

pub use cloud::{CheckReport, Cloud, CloudSink};
pub use control::{Closing, Control, serve_control};
pub use dedup::{Dedup, route_shape};
pub use error::EngineError;
pub use matcher::{KeyedCall, script_sha1};
pub use matcher_tx::TxEquivalent;
pub use notify::{DEFAULT_COOLDOWN, Notifier, Target};
pub use portable::{CUT, is_placeholder, like, likeness};
pub use queue::QueueHub;
pub use recorder::{RecordStats, Recorder};
pub use relay::{Relay, RelayQueue, Serving};
pub use replayer::{Divergence, Replayer};
pub use reproit_capsule::{
    Cipher, CipherError, Decoded, Hider, Known, Redactor, has_unreadable, is_compressed,
    is_redacted, link, masked_beyond_credentials, masked_fields, masked_inbound, message_strings,
    placeholder_ranges, unpack, wire,
};
pub use s3::{S3Config, S3Sink, SigningInput, sigv4_authorization};
pub use sink::Sink;
pub use store::Store;
pub use warn::printable;

/// Fills `buf` from the OS random source.
///
/// # Panics
/// When the OS random source fails, which leaves no safe way to make keys or nonces.
pub fn os_random(buf: &mut [u8]) {
    reproit_capsule::try_fill_random(buf).expect("the OS random source failed");
}

/// Unix time in milliseconds. A clock before 1970 reads as 0.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
