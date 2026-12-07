//! CLI errors. Each one tells the user what failed and what to do.

use std::fmt::Display;

use reproit_engine::sink::SinkError;

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("{0}")]
    Usage(String),
    #[error("reproit.toml: {0}")]
    Config(String),
    #[error("sink: {0}")]
    Sink(String),
    #[error("capture {0}: {1}")]
    Capture(String, String),
    #[error("{0}: {1}")]
    Io(String, String),
    #[error("build failed: {0}")]
    Build(String),
    #[error("sandbox: {0}. Use --no-sandbox for local debugging only")]
    Sandbox(String),
    #[error("replay: {0}")]
    Replay(String),
}

impl CliError {
    pub fn io(what: impl Display, error: &std::io::Error) -> CliError {
        CliError::Io(what.to_string(), error.to_string())
    }

    pub fn capture(id: impl Display, reason: impl Display) -> CliError {
        CliError::Capture(id.to_string(), reason.to_string())
    }

    /// The error for output: personal data in the text of a capture or a
    /// replay is masked (decision 241). A capture ID stays, because a
    /// millisecond time in it can pass the card check.
    pub fn masked(self) -> CliError {
        match self {
            CliError::Capture(id, reason) => {
                CliError::Capture(id, crate::commands::masked(&reason))
            }
            CliError::Replay(reason) => CliError::Replay(crate::commands::masked(&reason)),
            other => other,
        }
    }
}

impl From<SinkError> for CliError {
    fn from(error: SinkError) -> CliError {
        CliError::Sink(error.to_string())
    }
}
