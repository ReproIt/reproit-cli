use std::fmt;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ErrorCode {
    Adapter,
    Bounds,
    Cancelled,
    Campaign,
    Cleanup,
    Io,
    Oracle,
    Protocol,
    Timeout,
}

#[derive(Debug)]
pub struct Error {
    pub code: ErrorCode,
    message: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn campaign(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Campaign, message)
    }

    pub fn adapter(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Adapter, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::new(
            ErrorCode::Io,
            format!("The system operation failed: {error}"),
        )
    }
}

impl From<reproit_core::Error> for Error {
    fn from(_error: reproit_core::Error) -> Self {
        Self::new(ErrorCode::Protocol, "The protocol value is invalid.")
    }
}
