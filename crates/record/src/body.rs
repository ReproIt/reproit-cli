use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::RecordError;

/// Bytes in a capture. Valid UTF-8 is kept as text so that redaction and people can read it.
/// JSON: `{"text": "..."}` or `{"b64": "..."}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    Text(String),
    B64(String),
}

impl Default for Body {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl Body {
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::Text(text.to_owned()),
            Err(_) => Self::B64(STANDARD.encode(bytes)),
        }
    }

    /// # Errors
    /// A `b64` body is not valid base64.
    pub fn to_bytes(&self) -> Result<Vec<u8>, RecordError> {
        match self {
            Self::Text(text) => Ok(text.as_bytes().to_vec()),
            Self::B64(b64) => {
                STANDARD.decode(b64).map_err(|err| RecordError::invalid("body", err.to_string()))
            }
        }
    }

    /// The byte length, without a decode. A `b64` body counts 3 bytes per 4 characters, which
    /// can be up to 2 more than its decoded length because of padding.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::B64(b64) => b64.len() / 4 * 3,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::B64(_) => None,
        }
    }
}
