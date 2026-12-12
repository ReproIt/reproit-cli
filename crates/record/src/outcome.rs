//! The result of an operation, its error identity, and the verdicts that a compare can give.

use serde::{Deserialize, Serialize};

use crate::body::Body;
use crate::encode::digest_json;

type Headers = Vec<(String, String)>;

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
    pub fn new(status: u16, headers: Headers, body: Body, error: Option<ErrorIdentity>) -> Outcome {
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

    pub fn is_failure(&self) -> bool {
        self.status >= 500 || self.error.is_some()
    }
}

/// What replay of a check must give (decision 281). A verdict is a fixed
/// function of the replay result and this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expect {
    /// A success: the `expected` outcome. A failure: any end but the bug.
    #[default]
    Recorded,
    /// The `expected` outcome that `keep` stored: of a proven fix, or a
    /// failure that `--expect-failure` pinned.
    Kept,
    /// This status, from `keep --expect`. The recorded outcome is the bug.
    Status { status: u16 },
}

/// The error type of an operation whose caller cancelled it while a call
/// waited, such as a client that disconnected (decision 303).
pub const CANCELLED: &str = "cancelled";

/// The status of a cancelled operation: it sent no response. 499 is the
/// status that proxies log for a client that closed the request.
pub const CANCELLED_STATUS: u16 = 499;

/// What makes two failures the same bug. Grouping and rate limits use it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorIdentity {
    /// The error type: a panic, `assertion`, an exception class, `http_5xx`, or `crashed:<kind>`.
    pub error_type: String,
    /// The first stack frame in application code, as `file:line`. The line
    /// is shown, but it is not part of the group key.
    pub frame: String,
    /// The function of that frame, when the SDK can name it (old captures have none).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub function: String,
    pub route: String,
    /// Not part of the identity: it often holds values that change between runs.
    pub message: String,
}

impl ErrorIdentity {
    /// The group key, for file names, grouping, and rate limits. The line is
    /// not in it, so an edit above the error keeps the group.
    pub fn key(&self) -> String {
        let parts = [&self.error_type, self.file(), &self.function, &self.route];
        digest_json(&serde_json::json!(parts))["sha256:".len()..][..16].to_owned()
    }

    /// The same bug as `other`. A capture from before decision 178 has no
    /// function, so the function counts only when both have one.
    pub fn same_identity(&self, other: &ErrorIdentity) -> bool {
        let [mine_fn, their_fn] = [&self.function, &other.function];
        let functions = mine_fn.is_empty() || their_fn.is_empty() || mine_fn == their_fn;
        let file = |e: &ErrorIdentity| e.file().replace('\\', "/"); // One path form (339).
        let [mine, theirs] = [self, other].map(|e| (&e.error_type, file(e), &e.route));
        mine == theirs && functions
    }

    /// The frame without its line number.
    pub fn file(&self) -> &str {
        let number = |line: &str| !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit());
        match self.frame.rsplit_once(':') {
            Some((file, line)) if number(line) => file,
            _ => &self.frame,
        }
    }

    /// One line for people. A crash with no fatal error shows only its kind, never an empty place.
    pub fn describe(&self) -> String {
        let (function, frame, message) = (&self.function, &self.frame, &self.message);
        let parts = [(" in ", function), (" at ", frame), (": ", message)];
        let shown = parts.into_iter().filter(|(_, part)| !part.is_empty());
        let shown = shown.flat_map(|(prefix, part)| [prefix, part.as_str()]);
        let head = std::iter::once(self.error_type.as_str());
        head.chain(shown).collect()
    }
}

named_enum!(
    /// The result of a compare (`docs/design.md`, "Compare").
    Verdict { Fixed = "fixed", StillFails = "still_fails", DifferentFailure = "different_failure",
        Same = "same", Changed = "changed", Diverged = "diverged", Stale = "stale",
        Incomplete = "incomplete", Unsupported = "unsupported", }
);

impl Verdict {
    pub const DEFAULT_BLOCK: [Self; 3] = [Self::StillFails, Self::DifferentFailure, Self::Changed];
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

    /// Decision 339: one path form, so a frame from Windows is the same file.
    #[test]
    fn a_windows_frame_is_the_same_file() {
        let windows = ErrorIdentity {
            frame: "src\\main.rs:12".into(),
            ..identity("a")
        };
        assert!(windows.same_identity(&identity("a")));
        let other = ErrorIdentity {
            frame: "src\\lib.rs:12".into(),
            ..identity("a")
        };
        assert!(!other.same_identity(&identity("a")));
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
