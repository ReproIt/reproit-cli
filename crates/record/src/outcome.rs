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
        headers: Vec<(String, String)>,
        body: Body,
        error: Option<ErrorIdentity>,
    ) -> Outcome {
        let mut outcome = Outcome::undigested(status, headers, body, error);
        outcome.body_digest = outcome.body.digest();
        outcome
    }

    /// An outcome whose body digest is computed later. Record mode keeps every
    /// outcome in memory but captures few. Redaction fills the digest.
    pub fn undigested(
        status: u16,
        mut headers: Vec<(String, String)>,
        body: Body,
        error: Option<ErrorIdentity>,
    ) -> Outcome {
        for (name, _) in &mut headers {
            name.make_ascii_lowercase();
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
        let digest = digest_json(&serde_json::json!(self.identity()));
        digest.trim_start_matches("sha256:")[..16].to_owned()
    }

    pub fn same_identity(&self, other: &ErrorIdentity) -> bool {
        self.identity() == other.identity()
    }

    fn identity(&self) -> [&str; 3] {
        [&self.error_type, &self.frame, &self.route]
    }
}

named_enum!(
    /// The result of a compare. The labels come from the "Compare" and
    /// "API changes" sections of `docs/design.md`.
    Verdict {
        Fixed = "fixed",
        StillFails = "still_fails",
        DifferentFailure = "different_failure",
        Same = "same",
        Changed = "changed",
        Diverged = "diverged",
        Stale = "stale",
        Incomplete = "incomplete",
        Unsupported = "unsupported",
    }
);

impl Verdict {
    pub const DEFAULT_BLOCK: [Verdict; 3] = [
        Verdict::StillFails,
        Verdict::DifferentFailure,
        Verdict::Changed,
    ];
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
    fn verdict_name_is_its_stored_form() {
        for verdict in [
            Verdict::StillFails,
            Verdict::DifferentFailure,
            Verdict::Fixed,
        ] {
            let stored = serde_json::to_value(verdict).unwrap();
            assert_eq!(stored, verdict.as_str());
            assert_eq!(verdict.to_string(), verdict.as_str());
        }
        assert_eq!(
            serde_json::to_value(Verdict::StillFails).unwrap(),
            "still_fails"
        );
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
