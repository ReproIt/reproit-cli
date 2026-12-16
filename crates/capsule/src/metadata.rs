//! The redacted metadata of a capture, which Cloud lists without ever opening the sealed bytes.

use reproit_record::Capture;
use serde_json::{Value, json};

use crate::Redactor;

const MAX_FINGERPRINT: usize = 128;
const MAX_TEXT: usize = 500;

/// The redacted metadata of a capture: method and path without the query, status, error kind,
/// message, and frame. No header, body, call, or key. The redactor masks secret patterns before
/// each cut, so that a cut cannot break a secret out of its pattern.
#[must_use]
pub fn metadata(redactor: &Redactor, capture: &Capture) -> Value {
    let clean = |mut text: String, max: usize| {
        redactor.text(&mut text);
        text.chars().take(max).collect::<String>()
    };
    let (request, outcome) = (&capture.request, &capture.outcome);
    let path = request.target.split('?').next().unwrap_or_default();
    let route = clean(format!("{} {path}", request.method), MAX_TEXT);
    let error = outcome.error.as_ref();
    // A failed assert with no exception is an `assertion` error. Its reason is the message.
    let reason =
        outcome.capture_reason.clone().filter(|_| error.is_none()).map(|r| clean(r, usize::MAX));
    // The message often holds IDs, so it stays out of the fingerprint. Only the reason tells
    // two asserts apart, so its hash is in it.
    let fingerprint = match (error, &reason) {
        (Some(e), _) => format!("{}@{}", e.kind, e.frame.as_deref().unwrap_or(&route)),
        (None, Some(r)) => format!("assertion:{}@{route}", crate::redact::stable_hash(r)),
        (None, None) => format!("{}@{route}", outcome.status),
    };
    let kind = error.map(|e| e.kind.clone()).or(reason.as_ref().map(|_| "assertion".into()));
    let message = error.map(|e| e.message.clone()).or(reason);
    json!({
        "id": capture.id,
        "error_fingerprint": clean(fingerprint, MAX_FINGERPRINT),
        "status": capture.status,
        "service": capture.service,
        "trace_id": capture.trace_id,
        "http_status": outcome.status,
        "route": route,
        "error_kind": kind.map(|k| clean(k, MAX_TEXT)),
        "error_message": message.map(|m| clean(m, MAX_TEXT)),
        "origin": capture.origin,
        "kind": capture.kind,
        "name": capture.name.clone().map(|n| clean(n, usize::MAX)),
    })
}
