//! What leaves a recording process: record-time redaction, `RPIT1` sealing, and the redacted
//! metadata that goes to Repro It Cloud. The engine (native) and the edge recorder of the Rust
//! shim (wasm32) both use this code, so a capture has one set of rules wherever it is made.

mod cipher;
mod metadata;
mod redact;
pub mod wire;

pub use cipher::{Cipher, CipherError};
pub use metadata::metadata;
pub use redact::{
    Decoded, Hider, Known, Redactor, UNREADABLE, has_compressed, has_unreadable, is_compressed,
    is_redacted, link, masked_beyond_credentials, masked_fields, masked_inbound, message_strings,
    placeholder_ranges, unpack,
};

/// Fills `buf` from the OS random source. `None` when it fails, so a caller that must not
/// panic, such as the edge recorder inside a Worker, can drop the capture instead.
pub fn try_fill_random(buf: &mut [u8]) -> Option<()> {
    getrandom::getrandom(buf).ok()
}

/// `N` random bytes, or `None` when the OS random source fails.
#[must_use]
pub fn try_random<const N: usize>() -> Option<[u8; N]> {
    let mut buf = [0_u8; N];
    try_fill_random(&mut buf)?;
    Some(buf)
}
