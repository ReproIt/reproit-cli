use reproit_capsule::CipherError;
use reproit_record::RecordError;
use thiserror::Error;

/// Why an engine operation failed.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Cipher(#[from] CipherError),
    #[error("invalid object name: {0}")]
    InvalidName(String),
    #[error("capture {0} not found")]
    NotFound(String),
    #[error("{0}")]
    Record(#[from] RecordError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("S3 request failed with status {status}: {message}")]
    S3 { status: u16, message: String },
    #[error("Repro It Cloud refused the request with status {status}: {message}")]
    Cloud { status: u16, message: String },
    /// A capture that never reached the sink: its write queue was full, or it was not valid.
    #[error("capture dropped: {0}")]
    Dropped(&'static str),
    #[error("HTTP transport error: {0}")]
    Transport(String),
}

/// A reqwest error never carries its URL, because a presigned URL holds a signature.
impl From<reqwest::Error> for EngineError {
    fn from(err: reqwest::Error) -> Self {
        Self::Transport(err.without_url().to_string())
    }
}
