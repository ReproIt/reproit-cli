//! The stored record: one operation under test, the operations that ran
//! before it, its children, and the expected outcome.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::limits::ID_CHARS;
use crate::operation::Operation;
use crate::outcome::Outcome;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CaptureId(String);

impl CaptureId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CaptureId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if value.is_empty() || value.len() > ID_CHARS || !value.chars().all(valid_char) {
            return Err(format!("invalid capture id {value:?}"));
        }
        Ok(CaptureId(value))
    }
}

impl From<CaptureId> for String {
    fn from(value: CaptureId) -> String {
        value.0
    }
}

impl std::fmt::Display for CaptureId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The git SHA of the build that recorded the capture. A capture without a
/// revision is rejected.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Revision(String);

impl Revision {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Revision {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let hex = value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        if !(7..=64).contains(&value.len()) || !hex {
            return Err(format!(
                "invalid revision {value:?}: expected a lowercase git SHA"
            ));
        }
        Ok(Revision(value))
    }
}

impl From<Revision> for String {
    fn from(value: Revision) -> String {
        value.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Label {
    Failure,
    Success,
}

/// Whether replay can reproduce the capture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Replayability {
    Complete,
    /// A limit was hit: for example an inbound body above its limit.
    Incomplete {
        reason: String,
    },
    /// The operation used something replay does not support: for example a
    /// WebSocket or a Node.js worker thread.
    Unsupported {
        reason: String,
    },
}

/// The record that `reproit port` adds: where the check came from and each
/// change to the original.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ported {
    pub from: CaptureId,
    pub changes: Vec<PortChange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortChange {
    /// A JSON pointer into the capture, for example `/target/input/path`.
    pub pointer: String,
    pub before: Value,
    pub after: Value,
}

/// How a process ended during an operation. Signal names are portable
/// (`SIGSEGV`), so a capture from Linux compares with a replay on Windows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CrashKind {
    Signal {
        name: String,
    },
    ExitCode {
        code: i32,
    },
    OutOfMemory,
    /// The SDK found the operation unfinished at its next start, with no
    /// supervisor to see how the process ended.
    Unknown,
}

impl std::fmt::Display for CrashKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CrashKind::Signal { name } => formatter.write_str(name),
            CrashKind::ExitCode { code } => write!(formatter, "exit code {code}"),
            CrashKind::OutOfMemory => formatter.write_str("out of memory"),
            CrashKind::Unknown => formatter.write_str("an unknown cause"),
        }
    }
}

/// Why a crash capture was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrashSource {
    /// The process ended during the operation.
    Crashed,
    /// The supervisor saw memory use reach the threshold during the operation.
    MemoryPressure,
}

/// A target operation that did not finish because its process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crash {
    pub source: CrashSource,
    pub kind: CrashKind,
    /// The cgroup memory limit of the process, when it had one.
    pub memory_limit_bytes: Option<u64>,
    /// The peak memory use of the process or its cgroup, when it was seen.
    pub peak_memory_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub id: CaptureId,
    pub label: Label,
    pub revision: Revision,
    /// For example `rust` or `node 22.12.0`.
    pub runtime: String,
    pub sdk_version: String,
    /// The request ID header that links the capture to a frontend session.
    pub request_id: Option<String>,
    /// Milliseconds since the Unix epoch when the target ended.
    pub captured_at_ms: u64,
    pub replayability: Replayability,
    pub startup: Operation,
    /// Earlier operations in this process, oldest first.
    pub prefix: Vec<Operation>,
    pub target: Operation,
    /// Jobs and tasks caused by the prefix or the target.
    pub children: Vec<Operation>,
    pub expected: Outcome,
    pub ported: Option<Ported>,
    /// Set when the target did not finish because its process ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crash: Option<Crash>,
}

impl Capture {
    /// All operations in replay order: startup, prefix, target, children.
    pub fn operations(&self) -> impl Iterator<Item = &Operation> {
        std::iter::once(&self.startup)
            .chain(&self.prefix)
            .chain(std::iter::once(&self.target))
            .chain(&self.children)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_must_be_a_lowercase_sha() {
        assert!(Revision::try_from("abc1234".to_owned()).is_ok());
        assert!(Revision::try_from("abc123".to_owned()).is_err());
        assert!(Revision::try_from("ABC1234".to_owned()).is_err());
        assert!(Revision::try_from(String::new()).is_err());
        assert!(Revision::try_from("a".repeat(65)).is_err());
    }

    #[test]
    fn capture_id_is_lowercase() {
        assert!(CaptureId::try_from("f-01".to_owned()).is_ok());
        assert!(CaptureId::try_from("F-01".to_owned()).is_err());
        assert!(CaptureId::try_from("../x".to_owned()).is_err());
    }
}
