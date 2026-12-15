use thiserror::Error;

/// Why a record value is not valid.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecordError {
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("capture format {found} is not supported (this build reads format {expected})")]
    Format { found: u32, expected: u32 },
    #[error("invalid {field}: {reason}")]
    Invalid { field: &'static str, reason: String },
    #[error("{what} is too large: {size} > {limit}")]
    TooLarge { what: &'static str, size: usize, limit: usize },
}

impl RecordError {
    pub(crate) fn invalid(field: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid { field, reason: reason.into() }
    }

    /// `TooLarge` when `size` is over `limit`.
    pub(crate) fn check_size(what: &'static str, size: usize, limit: usize) -> Result<(), Self> {
        if size > limit { Err(Self::TooLarge { what, size, limit }) } else { Ok(()) }
    }
}

impl From<serde_json::Error> for RecordError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}
