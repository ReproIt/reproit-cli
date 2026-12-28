//! The placeholder `tok_<16 hex>` that stands for a secret, and the checks that read it back.

use std::sync::LazyLock;

use hmac::{Hmac, Mac};
use regex::Regex;
use reproit_record::Capture;
use sha2::Sha256;

use super::MASK;

const PLACEHOLDER: &str = "tok_";
pub(super) const PLACEHOLDER_LEN: usize = PLACEHOLDER.len() + 16;

/// True when redaction changed a value of the inbound request, so replay sent the app a request
/// that differs from the one that failed.
#[must_use]
pub fn masked_inbound(capture: &Capture) -> bool {
    let (headers, body) = capture.inbound();
    headers.iter().any(|(_, v)| is_redacted(v))
        || is_redacted(&capture.request.target)
        || body.as_text().is_some_and(is_redacted)
}

/// True when record-time redaction (`tok_<16 hex>`) or masking changed the text. Its exact
/// value is gone, so it cannot be compared.
#[must_use]
pub fn is_redacted(text: &str) -> bool {
    text.contains(MASK) || has_placeholder(text)
}

pub(super) fn has_placeholder(text: &str) -> bool {
    text.match_indices(PLACEHOLDER).any(|(at, _)| {
        let hex = text.get(at + PLACEHOLDER.len()..at + PLACEHOLDER.len() + 16);
        hex.is_some_and(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    })
}

/// `tok_` and the first 8 bytes of HMAC-SHA256(key, secret), in hex.
pub(super) fn placeholder(key: &[u8; 32], secret: &str) -> String {
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    mac.update(secret.as_bytes());
    format!("{PLACEHOLDER}{}", hex::encode(&mac.finalize().into_bytes()[..8]))
}

pub(super) static PLACEHOLDERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"tok_[0-9a-f]{16}").expect("fixed pattern"));

/// A hash of redacted text that is the same under every per-capture key of the placeholders.
pub(crate) fn stable_hash(text: &str) -> String {
    let text = PLACEHOLDERS.replace_all(text, PLACEHOLDER);
    hex::encode(&<Sha256 as sha2::Digest>::digest(text.as_bytes())[..6])
}
