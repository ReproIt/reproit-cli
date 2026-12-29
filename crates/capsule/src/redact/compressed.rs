//! What a capture with compressed bodies hides. Redaction and each output read them decoded, so that
//! a secret inside one is known. The stored bytes stay exact: the app gets them in replay.
//!
//! A secret of a compressed body leaves no sealed text in clear: the error, the assert reason, and
//! what a [`super::Hider`] masks. A body that cannot be decoded can hold any secret, so then the
//! error message and the reason are masked whole.

use reproit_record::Capture;

use super::parts::messages;
use crate::wire::compressed::{Decoded, MAX_CAPTURE_DECODED_BYTES, decode, is_compressed};

/// What stands for the free text of a capture whose secrets cannot all be known.
pub const UNREADABLE: &str = "[REDACTED] (a compressed body cannot be read, so its secrets are \
                              not known)";

/// True when a body of `capture` needs decoding before a reader can see its secrets.
#[must_use]
pub fn has_compressed(capture: &Capture) -> bool {
    messages(capture).iter().any(|(headers, body)| is_compressed(headers, body))
}

/// True when a compressed body of `capture` cannot be read, so not all its secrets are known.
#[must_use]
pub fn has_unreadable(capture: &Capture) -> bool {
    let mut budget = MAX_CAPTURE_DECODED_BYTES;
    let mut all = messages(capture).into_iter();
    all.any(|(headers, body)| matches!(decode(headers, body, &mut budget), Decoded::Unreadable))
}
