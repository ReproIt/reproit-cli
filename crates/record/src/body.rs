//! Request and response bodies.
//!
//! A body is stored in a form that replay can send again. JSON is parsed, so
//! redaction rules and compare ignore rules can address its fields. A body
//! above its limit is stored as a digest only: replay can still match it, but
//! it cannot send it again.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::encode::{canonical_json, digest};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "encoding", rename_all = "snake_case", deny_unknown_fields)]
pub enum Body {
    Empty,
    Json {
        value: Value,
    },
    Text {
        text: String,
    },
    Base64 {
        data: String,
    },
    /// The body was larger than its limit. Only its digest and size are kept.
    Digest {
        digest: String,
        size: u64,
    },
}

impl Body {
    /// Stores `bytes`, or only its digest when it is larger than `limit_bytes`.
    pub fn capture(bytes: &[u8], content_type: Option<&str>, limit_bytes: usize) -> Body {
        if bytes.is_empty() {
            return Body::Empty;
        }
        if bytes.len() > limit_bytes {
            return Body::Digest {
                digest: digest(bytes),
                size: bytes.len() as u64,
            };
        }
        let is_json = content_type.is_some_and(|value| value.contains("json"));
        if is_json && let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            return Body::Json { value };
        }
        match std::str::from_utf8(bytes) {
            Ok(text) => Body::Text {
                text: text.to_owned(),
            },
            Err(_) => Body::Base64 {
                data: STANDARD.encode(bytes),
            },
        }
    }

    /// The bytes to send again in replay. `None` when only a digest is stored.
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        match self {
            Body::Empty => Some(Vec::new()),
            Body::Json { value } => Some(canonical_json(value).into_bytes()),
            Body::Text { text } => Some(text.clone().into_bytes()),
            Body::Base64 { data } => STANDARD.decode(data).ok(),
            Body::Digest { .. } => None,
        }
    }

    /// A digest that is the same for the same logical content. JSON is
    /// digested in canonical form, so key order and whitespace do not matter.
    pub fn digest(&self) -> String {
        match self {
            Body::Digest { digest, .. } => digest.clone(),
            other => digest(&other.to_bytes().unwrap_or_default()),
        }
    }

    /// The size of the original body in bytes.
    pub fn size(&self) -> u64 {
        match self {
            Body::Digest { size, .. } => *size,
            other => other.to_bytes().map_or(0, |bytes| bytes.len() as u64),
        }
    }

    pub fn is_digest_only(&self) -> bool {
        matches!(self, Body::Digest { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_parsed_and_digest_ignores_key_order() {
        let first = Body::capture(br#"{"b":1, "a":2}"#, Some("application/json"), 64);
        let second = Body::capture(br#"{"a":2,"b":1}"#, Some("application/json"), 64);
        assert!(matches!(first, Body::Json { .. }));
        assert_eq!(first.digest(), second.digest());
    }

    #[test]
    fn body_at_limit_is_kept_and_above_limit_is_digest_only() {
        let at_limit = vec![b'a'; 16];
        assert_eq!(
            Body::capture(&at_limit, None, 16).to_bytes(),
            Some(at_limit.clone())
        );
        let above = vec![b'a'; 17];
        let body = Body::capture(&above, None, 16);
        assert!(body.is_digest_only());
        assert_eq!(body.size(), 17);
        assert_eq!(body.digest(), digest(&above));
    }

    #[test]
    fn binary_round_trips_through_base64() {
        let bytes = [0_u8, 159, 146, 150];
        let body = Body::capture(&bytes, Some("application/octet-stream"), 64);
        assert!(matches!(body, Body::Base64 { .. }));
        assert_eq!(body.to_bytes(), Some(bytes.to_vec()));
    }
}
