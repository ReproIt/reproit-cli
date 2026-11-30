//! The result of an operation, its error identity, and the verdicts that a
//! compare can give.

use serde::{Deserialize, Serialize};

use crate::body::Body;
use crate::encode::digest_json;

/// The result of one operation. For an HTTP operation `status` is the
/// response status. For a job, task, or cron run it is 200 when the handler
/// completed and 500 when it returned an error or panicked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub status: u16,
    /// Response headers, lowercase names. Compare ignore rules address them.
    pub headers: Vec<(String, String)>,
    /// The response body. Compare ignore rules address its JSON fields.
    pub body: Body,
    pub body_digest: String,
    pub error: Option<ErrorIdentity>,
}

impl Outcome {
    pub fn new(
        status: u16,
        mut headers: Vec<(String, String)>,
        body: Body,
        error: Option<ErrorIdentity>,
    ) -> Outcome {
        for (name, _) in &mut headers {
            *name = name.to_ascii_lowercase();
        }
        headers.sort();
        let body_digest = body.digest();
        Outcome {
            status,
            headers,
            body,
            body_digest,
            error,
        }
    }

    /// An outcome whose body digest is computed later. Record mode keeps every
    /// outcome in memory but captures few; redaction fills the digest.
    pub fn undigested(
        status: u16,
        mut headers: Vec<(String, String)>,
        body: Body,
        error: Option<ErrorIdentity>,
    ) -> Outcome {
        for (name, _) in &mut headers {
            *name = name.to_ascii_lowercase();
        }
        headers.sort();
        Outcome {
            status,
            headers,
            body,
            body_digest: String::new(),
            error,
        }
    }

    /// A 5xx status, a thrown error, a panic, or an assertion.
    pub fn is_failure(&self) -> bool {
        self.status >= 500 || self.error.is_some()
    }
}

/// What makes two failures the same bug. Grouping and rate limits use it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorIdentity {
    /// The error type: a panic, `assertion`, an exception class, or `http_5xx`.
    pub error_type: String,
    /// The first stack frame in application code, as `file:line`.
    pub frame: String,
    /// The route or job name.
    pub route: String,
    /// The message. It is not part of the identity, because it often holds
    /// values that change between runs.
    pub message: String,
}

impl ErrorIdentity {
    /// A stable key for file names and grouping.
    pub fn key(&self) -> String {
        let digest = digest_json(&serde_json::json!([
            self.error_type,
            self.frame,
            self.route
        ]));
        digest.trim_start_matches("sha256:")[..16].to_owned()
    }

    pub fn same_identity(&self, other: &ErrorIdentity) -> bool {
        self.error_type == other.error_type
            && self.frame == other.frame
            && self.route == other.route
    }
}

/// The result of a compare. The labels come from the "Compare" and
/// "API changes" sections of `docs/design.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Fixed,
    StillFails,
    DifferentFailure,
    Same,
    Changed,
    Diverged,
    Stale,
    Incomplete,
    Unsupported,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Fixed => "fixed",
            Verdict::StillFails => "still_fails",
            Verdict::DifferentFailure => "different_failure",
            Verdict::Same => "same",
            Verdict::Changed => "changed",
            Verdict::Diverged => "diverged",
            Verdict::Stale => "stale",
            Verdict::Incomplete => "incomplete",
            Verdict::Unsupported => "unsupported",
        }
    }

    /// The default `[check] block` list.
    pub const DEFAULT_BLOCK: [Verdict; 3] = [
        Verdict::StillFails,
        Verdict::DifferentFailure,
        Verdict::Changed,
    ];
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(message: &str) -> ErrorIdentity {
        ErrorIdentity {
            error_type: "panic".into(),
            frame: "src/main.rs:10".into(),
            route: "GET /todos".into(),
            message: message.into(),
        }
    }

    #[test]
    fn identity_key_ignores_message() {
        assert_eq!(identity("a").key(), identity("b").key());
        assert!(identity("a").same_identity(&identity("b")));
    }

    #[test]
    fn failure_is_5xx_or_error() {
        let ok = Outcome::new(200, vec![], Body::Empty, None);
        let server_error = Outcome::new(503, vec![], Body::Empty, None);
        let assertion = Outcome::new(200, vec![], Body::Empty, Some(identity("x")));
        assert!(!ok.is_failure());
        assert!(server_error.is_failure());
        assert!(assertion.is_failure());
    }
}
