//! One unit of work with its own effects: a startup, an HTTP request, a job,
//! a spawned task, or a cron run.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::body::Body;
use crate::effect::Effect;
use crate::limits::ID_CHARS;
use crate::outcome::Outcome;

checked_string!(
    /// An operation ID. The SDK assigns IDs that replay can derive again:
    /// `startup`, `h<n>` for requests, `<parent>/t<n>` for the n-th task a parent
    /// spawns, and `<parent>/j<n>` for the n-th job it enqueues.
    OperationId,
    |value| {
        let valid_char =
            |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':');
        !value.is_empty() && value.len() <= ID_CHARS && value.chars().all(valid_char)
    },
    "invalid operation id {:?}"
);

impl OperationId {
    pub const STARTUP: &'static str = "startup";

    pub fn startup() -> OperationId {
        OperationId(Self::STARTUP.to_owned())
    }

    /// The ID of the `index`-th child of `self`. `tag` is `t` for a task and `j` for a job.
    #[must_use]
    pub fn child(&self, tag: char, index: u32) -> OperationId {
        OperationId(format!("{}/{tag}{index}", self.0))
    }
}

named_enum!(OperationKind { Startup = "startup", Http = "http", Job = "job", Task = "task",
    Cron = "cron", });

/// What started the operation, stored as `{"kind": "...", "input": {...}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "input", rename_all = "snake_case")]
pub enum Input {
    Startup {},
    Http {
        method: String,
        /// The path and query, for example `/todos?done=true`.
        path: String,
        headers: Vec<(String, String)>,
        body: Body,
    },
    /// One queue message. `message` is the payload the handler receives.
    Job {
        message: Value,
    },
    Task {},
    Cron {
        schedule: String,
    },
}

pub type HttpParts<'a> = (&'a mut String, &'a mut [(String, String)], &'a mut Body);

impl Input {
    /// The request declared a body (`content-length` above 0, or
    /// `transfer-encoding`), and the recording holds no byte of it: the
    /// process ended before the body came. Replay sends the head and holds
    /// the body open, as the app saw it (decisions 327 and 328).
    pub fn body_missing(&self) -> bool {
        let Input::Http {
            headers,
            body: Body::Empty,
            ..
        } = self
        else {
            return false;
        };
        headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("transfer-encoding")
                || name.eq_ignore_ascii_case("content-length")
                    && value.trim().parse::<u64>().is_ok_and(|bytes| bytes > 0)
        })
    }

    pub fn kind(&self) -> OperationKind {
        match self {
            Input::Startup {} => OperationKind::Startup,
            Input::Http { .. } => OperationKind::Http,
            Input::Job { .. } => OperationKind::Job,
            Input::Task {} => OperationKind::Task,
            Input::Cron { .. } => OperationKind::Cron,
        }
    }

    pub fn http_mut(&mut self) -> Option<HttpParts<'_>> {
        match self {
            Input::Http {
                path,
                headers,
                body,
                ..
            } => Some((path, headers, body)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Operation {
    pub id: OperationId,
    /// The route template (`POST /todos/{id}`) or the job, task, or cron name.
    pub name: String,
    pub parent: Option<OperationId>,
    #[serde(flatten)]
    pub input: Input,
    /// In completion order.
    pub effects: Vec<Effect>,
    pub outcome: Outcome,
    /// Seeded replay runs overlapping operations at the same time. Old captures have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<Span>,
}

impl Operation {
    pub fn kind(&self) -> OperationKind {
        self.input.kind()
    }
}

/// Microseconds from the start of the recording process (a monotonic clock)
/// to the start and the end of an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start_us: u64,
    pub end_us: u64,
}

impl Span {
    pub fn overlaps(self, other: Span) -> bool {
        self.start_us < other.end_us && other.start_us < self.end_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_id_accepts_derived_ids_and_rejects_others() {
        let parent = OperationId::try_from("h12".to_owned()).unwrap();
        assert_eq!(parent.child('t', 0).as_str(), "h12/t0");
        assert!(OperationId::try_from(String::new()).is_err());
        assert!(OperationId::try_from("a b".to_owned()).is_err());
        assert!(OperationId::try_from("a".repeat(ID_CHARS)).is_ok());
        assert!(OperationId::try_from("a".repeat(ID_CHARS + 1)).is_err());
    }
}
