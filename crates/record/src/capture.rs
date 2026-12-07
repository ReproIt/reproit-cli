//! The stored record: one operation under test, the operations that ran
//! before it, its children, and the expected outcome.

use std::iter::once;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::limits::ID_CHARS;
use crate::operation::Operation;
use crate::outcome::Outcome;

checked_string!(
    CaptureId,
    |value| {
        let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        !value.is_empty() && value.len() <= ID_CHARS && value.chars().all(valid_char)
    },
    "invalid capture id {:?}"
);

checked_string!(
    /// The git SHA of the build that recorded the capture. A capture without a
    /// revision is rejected.
    Revision,
    |value| {
        let hex = |c: char| c.is_ascii_hexdigit() && !c.is_ascii_uppercase();
        (7..=64).contains(&value.len()) && value.chars().all(hex)
    },
    "invalid revision {:?}: expected a lowercase git SHA"
);

/// The capture format that this build writes and the newest that it reads. A
/// build reads every format up to its own, so old captures and kept checks
/// stay readable (design "Record format").
pub const FORMAT: u32 = 1;

/// A capture format version from 1 to [`FORMAT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Format(u32);

impl Format {
    pub const CURRENT: Format = Format(FORMAT);

    pub fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for Format {
    type Error = String;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(1..=FORMAT).contains(&value) {
            return Err(format!("format {value} is not between 1 and {FORMAT}"));
        }
        Ok(Format(value))
    }
}

impl From<Format> for u32 {
    fn from(format: Format) -> u32 {
        format.0
    }
}

/// The error for a record of a format newer than [`FORMAT`]. `subject` names
/// the record, for example `capture f-1`.
pub fn newer_format(subject: &str, found: u64) -> String {
    format!(
        "{subject} has format {found}, but this reproit reads format {FORMAT} and older. \
         Upgrade the reproit CLI."
    )
}

named_enum!(Label { Failure = "failure", Success = "success", });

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

/// The record that `reproit port` adds: where the check came from and each change to the original.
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
    /// The SDK found the operation unfinished at its next start, so no one
    /// saw how the process ended.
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

named_enum!(
    /// Why a crash capture was made.
    CrashSource {
        /// The process ended during the operation.
        Crashed = "crashed",
        /// The SDK saw memory use reach the threshold during the operation.
        MemoryPressure = "memory_pressure",
    }
);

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
    pub format: Format,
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
    /// The ID (never the value) of the `REPROIT_REDACT_KEY` that made the masks.
    /// `None` for masks with a key per process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_key: Option<String>,
    /// The hex of each mask of a `[redact] fields` value, sorted: the
    /// `subjects/<hex>/<id>` index that `remove --subject` reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
}

impl Capture {
    /// All operations in replay order: startup, prefix, target, children.
    pub fn operations(&self) -> impl Iterator<Item = &Operation> {
        let head = once(&self.startup).chain(&self.prefix);
        head.chain(once(&self.target)).chain(&self.children)
    }

    pub fn operations_mut(&mut self) -> impl Iterator<Item = &mut Operation> {
        let head = once(&mut self.startup).chain(&mut self.prefix);
        head.chain(once(&mut self.target)).chain(&mut self.children)
    }

    /// The longest time that a call of the target had waited for its result
    /// when the process crashed. Replay ends as the crash after it (decision 240).
    pub fn pending_wait_ms(&self) -> Option<u64> {
        self.target
            .effects
            .iter()
            .filter_map(|e| e.pending_ms)
            .max()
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
