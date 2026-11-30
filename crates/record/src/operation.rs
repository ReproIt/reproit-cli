//! One unit of work with its own effects: a startup, an HTTP request, a job,
//! a spawned task, or a cron run.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::body::Body;
use crate::effect::Effect;
use crate::limits::ID_CHARS;
use crate::outcome::Outcome;

/// An operation ID. The SDK assigns IDs that replay can derive again:
/// `startup`, `h<n>` for requests, `<parent>/t<n>` for the n-th task a parent
/// spawns, and `<parent>/j<n>` for the n-th job it enqueues.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OperationId(String);

impl OperationId {
    pub const STARTUP: &'static str = "startup";

    pub fn startup() -> OperationId {
        OperationId(Self::STARTUP.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The ID of the `index`-th child of `self`. `tag` is `t` for a task and
    /// `j` for a job.
    #[must_use]
    pub fn child(&self, tag: char, index: u32) -> OperationId {
        OperationId(format!("{}/{tag}{index}", self.0))
    }
}

impl TryFrom<String> for OperationId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid_char =
            |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':');
        if value.is_empty() || value.len() > ID_CHARS || !value.chars().all(valid_char) {
            return Err(format!("invalid operation id {value:?}"));
        }
        Ok(OperationId(value))
    }
}

impl From<OperationId> for String {
    fn from(value: OperationId) -> String {
        value.0
    }
}

impl std::fmt::Display for OperationId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Startup,
    Http,
    Job,
    Task,
    Cron,
}

/// What started the operation. The serialized form is
/// `{"kind": "...", "input": {...}}`.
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

impl Input {
    pub fn kind(&self) -> OperationKind {
        match self {
            Input::Startup {} => OperationKind::Startup,
            Input::Http { .. } => OperationKind::Http,
            Input::Job { .. } => OperationKind::Job,
            Input::Task {} => OperationKind::Task,
            Input::Cron { .. } => OperationKind::Cron,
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
}

impl Operation {
    pub fn kind(&self) -> OperationKind {
        self.input.kind()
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
