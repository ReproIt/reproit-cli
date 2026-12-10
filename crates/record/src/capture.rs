//! The stored record: one operation under test, the operations that ran
//! before it, its children, and the expected outcome.

use std::iter::once;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::effect::Effect;
use crate::limits::ID_CHARS;
use crate::operation::{Operation, OperationId, Span};
use crate::outcome::{CANCELLED, Expect, Outcome};

checked_string!(
    /// `f-` or `s-`, then a digit (decision 344). No command name has a dash, so
    /// `reproit <id>` never takes the place of a command.
    CaptureId,
    |value| {
        let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        let mut start = value.chars();
        let tag = matches!(start.next(), Some('f' | 's')) && start.next() == Some('-');
        let digit = start.next().is_some_and(|c| c.is_ascii_digit());
        tag && digit && value.len() <= ID_CHARS && value.chars().all(valid_char)
    },
    "{:?} is not a capture ID: an ID is f- or s-, then digits, as `reproit bugs` lists"
);

checked_string!(
    /// The git SHA of the build that recorded the capture. A capture without one is rejected.
    Revision,
    |value| {
        let hex = |c: char| c.is_ascii_hexdigit() && !c.is_ascii_uppercase();
        (7..=64).contains(&value.len()) && value.chars().all(hex)
    },
    "invalid revision {:?}: expected a lowercase git SHA"
);

/// The capture format that this build writes and reads. Format 2 stores a call
/// as a start and an end (decision 279), and no build reads format 1.
pub const FORMAT: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32")]
pub struct Format(u32);

impl Format {
    pub const CURRENT: Format = Format(FORMAT);
}

impl TryFrom<u32> for Format {
    type Error = String;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        let wrong = || format!("format {value} is not {FORMAT}");
        (value == FORMAT).then_some(Format(value)).ok_or_else(wrong)
    }
}

/// The error for a record of a format newer than [`FORMAT`]. `subject` names
/// the record, for example `capture f-1`.
pub fn newer_format(subject: &str, found: u64) -> String {
    format!(
        "{subject} has format {found}, but this reproit reads format {FORMAT}. \
         Upgrade the reproit CLI."
    )
}

named_enum!(Label { Failure = "failure", Success = "success", });

// The system of the server that recorded a capture (decision 339).
named_enum!(Os { Linux = "linux", Macos = "macos", Windows = "windows", });

impl Os {
    /// The system of this build. `None` on a system that the SDKs do not support.
    pub const HOST: Option<Os> = match std::env::consts::OS.as_bytes() {
        b"linux" => Some(Os::Linux),
        b"macos" => Some(Os::Macos),
        b"windows" => Some(Os::Windows),
        _ => None,
    };
}

/// Whether replay can reproduce the capture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Replayability {
    Complete,
    /// A limit was hit: for example an inbound body above its limit.
    Incomplete {
        reason: String,
        /// The operations at the effect limit, when that is the only limit hit:
        /// replay runs, and only a call past their cut is incomplete (306).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cut: Vec<OperationId>,
    },
    /// The operation used what replay does not support: a WebSocket, a Node.js worker thread.
    Unsupported {
        reason: String,
    },
}

impl Replayability {
    /// The operations whose effect limit is the only limit hit (decision 306).
    pub fn cut(&self) -> &[OperationId] {
        let Replayability::Incomplete { cut, .. } = self else {
            return &[];
        };
        cut
    }
}

/// The proof of a fix in a kept check (decision 343): `keep` saw the recorded failure on
/// `reproduced` and the fix pass on `fixed`. It is in git, so it has the trust of the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeptProof {
    pub reproduced: Os,
    pub fixed: Os,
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
/// `Unknown`: the SDK found the operation unfinished at its next start, so
/// no one saw how the process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CrashKind {
    Signal { name: String },
    ExitCode { code: i32 },
    OutOfMemory,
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
    /// The system that recorded the capture. `None`: an unknown system (before decision 339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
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
    #[serde(default)]
    pub expect: Expect,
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
    /// The proof of the fix that `keep` saw (decision 343). `None`: no proof, as in a check
    /// that still fails or one kept before decision 343.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<KeptProof>,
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

    /// The time from the start of the target to the crash or the cancel, when
    /// a call of the target, or a crash target for its missing body (decision
    /// 328), still waited then. Replay ends as the crash or the cancel after
    /// it (decisions 240 and 303). Replay counts from the start of the target,
    /// and a call can start long after it (a retry past the cut of decision
    /// 306), so its own wait is only a floor (decision 348).
    pub fn pending_wait_ms(&self) -> Option<u64> {
        let ms = |s: Span| s.end_us.saturating_sub(s.start_us) / 1000;
        let span = self.target.span.map_or(0, ms);
        let body = (self.crash.is_some() && self.body_missing()).then_some(span);
        let waits = self.target.effects.iter().filter_map(Effect::waited_ms);
        waits.max().map(|waited| waited.max(span)).or(body)
    }

    /// The process ended before the request body of the target came (`Input::body_missing`).
    pub fn body_missing(&self) -> bool {
        self.target.input.body_missing()
    }

    /// The caller cancelled the target while a call waited (decision 303).
    pub fn cancelled(&self) -> bool {
        let error = self.target.outcome.error.as_ref();
        error.is_some_and(|e| e.error_type == CANCELLED) && self.pending_wait_ms().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::Body;
    use crate::operation::Input;

    #[test]
    fn revision_must_be_a_lowercase_sha() {
        assert!(Revision::try_from("abc1234".to_owned()).is_ok());
        assert!(Revision::try_from("abc123".to_owned()).is_err());
        assert!(Revision::try_from("ABC1234".to_owned()).is_err());
        assert!(Revision::try_from(String::new()).is_err());
        assert!(Revision::try_from("a".repeat(65)).is_err());
    }

    /// Decision 344: an ID starts with `f-` or `s-` and a digit, so no word is an ID.
    #[test]
    fn capture_id_is_a_tag_a_dash_and_digits() {
        for id in ["f-01", "s-1796315793721-1a", "f-1-copy"] {
            assert!(CaptureId::try_from(id.to_owned()).is_ok(), "{id}");
        }
        for id in [
            "F-01", "../x", "f-", "f", "x-1", "f-x1", "f1", "fix", "-1", "",
        ] {
            assert!(CaptureId::try_from(id.to_owned()).is_err(), "{id}");
        }
    }

    /// Decision 339: a capture stores the system that recorded it, and one
    /// from before that stores none and still loads, as an unknown system.
    #[test]
    fn a_capture_names_its_system() {
        let mut capture = crate::encode::tests::sample_capture();
        let json = crate::encode_capture(&capture).unwrap();
        assert!(!String::from_utf8_lossy(&json).contains("\"os\""));
        assert_eq!(crate::decode_capture(&json).unwrap().os, None);
        for (os, name) in [
            (Os::Linux, "linux"),
            (Os::Macos, "macos"),
            (Os::Windows, "windows"),
        ] {
            capture.os = Some(os);
            let json = crate::encode_capture(&capture).unwrap();
            assert!(String::from_utf8_lossy(&json).contains(&format!("\"os\":\"{name}\"")));
            assert_eq!(crate::decode_capture(&json).unwrap().os, Some(os));
        }
        assert!(
            Os::HOST.is_some(),
            "the SDKs run on Linux, macOS, and Windows"
        );
    }

    /// Decision 343: a kept check stores the proof of its fix in format 2. A check from
    /// before it stores none and still loads. A proof with another field is invalid.
    #[test]
    fn a_kept_check_holds_the_proof_of_its_fix() {
        let mut capture = crate::encode::tests::sample_capture();
        let json = crate::encode_capture(&capture).unwrap();
        assert!(!String::from_utf8_lossy(&json).contains("\"proof\""));
        assert_eq!(crate::decode_capture(&json).unwrap().proof, None);
        let proof = KeptProof {
            reproduced: Os::Windows,
            fixed: Os::Linux,
        };
        capture.proof = Some(proof);
        let json = crate::encode_capture(&capture).unwrap();
        let text = String::from_utf8_lossy(&json).into_owned();
        let stored = r#""proof":{"fixed":"linux","reproduced":"windows"}"#;
        assert!(text.contains(stored), "{text}");
        assert_eq!(crate::decode_capture(&json).unwrap().proof, Some(proof));
        let extra = text.replace(
            stored,
            r#""proof":{"fixed":"linux","reproduced":"windows","x":1}"#,
        );
        assert!(crate::decode_capture(extra.as_bytes()).is_err());
    }

    /// An OOM kill came after the headers of the target and before its body
    /// (trial 41). It waited for the body from its start to the crash.
    #[test]
    fn a_crash_target_waits_for_a_body_that_never_came() {
        let mut capture = crate::encode::tests::sample_capture();
        capture.target.effects.clear();
        capture.target.span = Some(crate::Span {
            start_us: 1_000,
            end_us: 2_501_000,
        });
        let length = |bytes: &str| {
            let headers = vec![("Content-Length".to_owned(), bytes.to_owned())];
            let body = Body::Empty;
            let path = "/customers".to_owned();
            let method = "POST".to_owned();
            Input::Http {
                method,
                path,
                headers,
                body,
            }
        };
        capture.target.input = length("85050");
        assert!(capture.body_missing());
        assert_eq!(capture.pending_wait_ms(), None, "only a crash target waits");
        capture.crash = Some(Crash {
            source: CrashSource::Crashed,
            kind: CrashKind::Unknown,
            memory_limit_bytes: None,
            peak_memory_bytes: None,
        });
        assert_eq!(capture.pending_wait_ms(), Some(2_500));
        capture.target.span = None;
        assert_eq!(capture.pending_wait_ms(), Some(0));
        for bytes in ["0", "x", ""] {
            capture.target.input = length(bytes);
            assert!(!capture.body_missing(), "{bytes:?}");
            assert_eq!(capture.pending_wait_ms(), None);
        }
    }

    /// A Node.js test failed on a loaded Mac: an update retried for 60 s,
    /// past the cut of decision 306, and the retry at the kill had waited
    /// 300 ms. Replay of the fix, which waits 2 s, stopped after 1.3 s as the
    /// crash (decision 348). The crash comes 60 s after the target starts.
    #[test]
    fn a_call_with_no_end_waits_from_the_start_of_the_target() {
        let mut capture = crate::encode::tests::sample_capture();
        let mut late = capture.target.effects[0].clone();
        late.end = crate::End::Missing { waited_ms: 300 };
        capture.target.effects.push(late);
        capture.target.span = Some(crate::Span {
            start_us: 250_000,
            end_us: 60_250_000,
        });
        assert_eq!(capture.pending_wait_ms(), Some(60_000));
        // An older capture with no span keeps the wait of the call.
        capture.target.span = None;
        assert_eq!(capture.pending_wait_ms(), Some(300));
        // A span that ends before the wait does not cut it short.
        capture.target.span = Some(crate::Span {
            start_us: 0,
            end_us: 100_000,
        });
        assert_eq!(capture.pending_wait_ms(), Some(300));
        capture.target.effects.pop();
        assert_eq!(capture.pending_wait_ms(), None, "no call waits");
    }
}
