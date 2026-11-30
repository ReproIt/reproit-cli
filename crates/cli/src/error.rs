//! CLI errors. Each one tells the user what failed and what to do.

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("{0}")]
    Usage(String),
    #[error("reproit.toml: {0}")]
    Config(String),
    #[error("sink: {0}")]
    Sink(String),
    #[error("capture {id}: {reason}")]
    Capture { id: String, reason: String },
    #[error("{what}: {reason}")]
    Io { what: String, reason: String },
    #[error("build failed: {0}")]
    Build(String),
    #[error("sandbox: {0}. Use --no-sandbox for local debugging only")]
    Sandbox(String),
    #[error("replay: {0}")]
    Replay(String),
}

impl CliError {
    pub fn io(what: &str, error: &std::io::Error) -> CliError {
        CliError::Io {
            what: what.to_owned(),
            reason: error.to_string(),
        }
    }
}
