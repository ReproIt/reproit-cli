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
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorIdentity {
    /// The error type: a panic, `assertion`, an exception class, `http_5xx`,
    /// or `crashed:<kind>`.
    pub error_type: String,
    /// The first stack frame in application code, as `file:line`. The line
    /// is shown, but it is not part of the group key.
    pub frame: String,
    /// The function of that frame, when the SDK can name it. Captures made
    /// before decision 178 have none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub function: String,
    /// The route or job name.
    pub route: String,
    /// The message. It is not part of the identity, because it often holds
    /// values that change between runs.
    pub message: String,
}

impl ErrorIdentity {
    /// The group key, for file names, grouping, and rate limits: the error
    /// type, the file and function of the frame, and the route. The line is
    /// not in it, so an edit above the error keeps the group.
    pub fn key(&self) -> String {
        let parts = [&self.error_type, self.file(), &self.function, &self.route];
        short_digest(&serde_json::json!(parts))
    }

    /// The key before decision 178, with the line. Triage items stored
    /// under it still apply to the captures that have it.
    pub fn legacy_key(&self) -> String {
        short_digest(&serde_json::json!([
            self.error_type,
            self.frame,
            self.route
        ]))
    }

    /// The same bug as `other`. A capture from before decision 178 has no
    /// function, so the function counts only when both have one.
    pub fn same_identity(&self, other: &ErrorIdentity) -> bool {
        let functions = self.function.is_empty()
            || other.function.is_empty()
            || self.function == other.function;
        self.error_type == other.error_type
            && self.file() == other.file()
            && self.route == other.route
            && functions
    }

    /// The frame without its line number.
    pub fn file(&self) -> &str {
        match self.frame.rsplit_once(':') {
            Some((file, line)) if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) => {
                file
            }
            _ => &self.frame,
        }
    }

    /// One line for people: the type, then the function, the place, and the
    /// message when they are known. A crash with no fatal error shows only
    /// its kind, never an empty place.
    pub fn describe(&self) -> String {
        let mut text = self.error_type.clone();
        for (prefix, part) in [(" in ", &self.function), (" at ", &self.frame)] {
            if !part.is_empty() {
                text.push_str(prefix);
                text.push_str(part);
            }
        }
        if !self.message.is_empty() {
            text.push_str(": ");
            text.push_str(&self.message);
        }
        text
    }
}

fn short_digest(value: &serde_json::Value) -> String {
    let digest = digest_json(value);
    digest.trim_start_matches("sha256:")[..16].to_owned()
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
            function: "todos::list".into(),
            route: "GET /todos".into(),
            message: message.into(),
        }
    }

    #[test]
    fn identity_key_ignores_message() {
        assert_eq!(identity("a").key(), identity("b").key());
        assert!(identity("a").same_identity(&identity("b")));
    }

    /// Trial 10 saw one bug split into `server.js:93` and `:94` after an
    /// unrelated edit above it.
    #[test]
    fn a_moved_line_keeps_the_group() {
        let before = identity("a");
        let moved = ErrorIdentity {
            frame: "src/main.rs:11".into(),
            ..identity("a")
        };
        assert_eq!(before.key(), moved.key());
        assert!(before.same_identity(&moved));
        assert_ne!(before.legacy_key(), moved.legacy_key());
        // Another function, file, or error kind is another group.
        let other_function = ErrorIdentity {
            function: "todos::create".into(),
            ..identity("a")
        };
        let other_file = ErrorIdentity {
            frame: "src/lib.rs:10".into(),
            ..identity("a")
        };
        let other_kind = ErrorIdentity {
            error_type: "assertion".into(),
            ..identity("a")
        };
        for other in [other_function, other_file, other_kind] {
            assert_ne!(before.key(), other.key());
            assert!(!before.same_identity(&other));
        }
    }

    #[test]
    fn an_identity_with_no_function_matches_by_file() {
        let old = ErrorIdentity {
            function: String::new(),
            frame: "src/main.rs:30".into(),
            ..identity("a")
        };
        assert!(old.same_identity(&identity("a")));
        assert_ne!(old.key(), identity("a").key());
        // The serialized form of an identity with no function is unchanged.
        let json = serde_json::to_value(&old).unwrap();
        assert!(json.get("function").is_none());
        assert_eq!(old.legacy_key(), {
            let parts = ["panic", "src/main.rs:30", "GET /todos"];
            short_digest(&serde_json::json!(parts))
        });
    }

    #[test]
    fn file_drops_only_a_line_number() {
        let file = |frame: &str| {
            let identity = ErrorIdentity {
                frame: frame.into(),
                ..ErrorIdentity::default()
            };
            identity.file().to_owned()
        };
        assert_eq!(file("server.js:93"), "server.js");
        assert_eq!(file("C:/app/server.js:93"), "C:/app/server.js");
        assert_eq!(file("server.js"), "server.js");
        assert_eq!(file("server.js:"), "server.js:");
        assert_eq!(file(""), "");
    }

    #[test]
    fn a_crash_with_no_place_names_its_kind() {
        let crash = ErrorIdentity {
            error_type: "crashed:SIGKILL".into(),
            route: "POST /orders".into(),
            ..ErrorIdentity::default()
        };
        assert_eq!(crash.describe(), "crashed:SIGKILL");
        let full = identity("boom").describe();
        assert_eq!(full, "panic in todos::list at src/main.rs:10: boom");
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
