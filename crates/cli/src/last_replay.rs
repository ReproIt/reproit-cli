//! The structure of the latest local replay, for `reproit bugreport`. It holds an ID, a verdict,
//! and numbers. It never holds SQL, values, or an error text.

use std::path::Path;

use anyhow::{Context, Result};
use reproit_engine::Divergence;
use reproit_record::{Body, Call, CaptureId, collapse_sql};
use serde::{Deserialize, Serialize};

use crate::project::Project;
use crate::verdict::Verdict;

/// The file is a few hundred bytes. A larger one is not from this command.
const MAX_BYTES: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastReplay {
    pub capture_id: CaptureId,
    pub verdict: Verdict,
    /// The app diverged before the replayed request or job began.
    pub startup: bool,
    /// The number of the recorded call that replay expected, as `n` in the report. `None` when
    /// nothing diverged, or when every recorded call of that protocol was used.
    pub diverged_at_call: Option<usize>,
    /// The diverged call has the SQL of the expected one, so only its parameters changed.
    pub same_sql_different_params: bool,
}

impl LastReplay {
    #[must_use]
    pub fn new(capture_id: CaptureId, verdict: Verdict, diverged: Option<&Divergence>) -> Self {
        let expected = diverged.and_then(|d| Some((&d.actual.call, &d.expected.as_ref()?.call)));
        Self {
            capture_id,
            verdict,
            startup: diverged.is_some_and(|d| d.startup),
            diverged_at_call: diverged.and_then(|d| d.at_call),
            same_sql_different_params: expected.is_some_and(|(a, b)| only_params_differ(a, b)),
        }
    }

    /// Replaces the file at once, because `check` replays several captures at the same time.
    ///
    /// # Errors
    /// The file cannot be written.
    pub fn save(&self, project: &Project) -> Result<()> {
        let path = project.last_replay_path();
        let temp = path.with_file_name(format!(".last-replay.{}.tmp", self.capture_id));
        let json = serde_json::to_vec(self)?;
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&temp, json))
            .and_then(|()| std::fs::rename(&temp, &path))
            .with_context(|| format!("cannot write {}", path.display()))
    }

    /// The saved replay, or `None` when there is none.
    ///
    /// # Errors
    /// The file cannot be read, or this command did not write it.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            meta => anyhow::ensure!(meta?.len() <= MAX_BYTES, "too large"),
        }
        Ok(Some(serde_json::from_slice(&std::fs::read(path)?)?))
    }
}

/// Removes the saved replay, so that a replay that ends in an error leaves no old verdict.
///
/// # Errors
/// The file exists and cannot be removed.
pub fn forget(project: &Project) -> Result<()> {
    let path = project.last_replay_path();
    match std::fs::remove_file(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn only_params_differ(a: &Call, b: &Call) -> bool {
    let (Some((a_sql, a_params)), Some((b_sql, b_params))) = (statement(a), statement(b)) else {
        return false;
    };
    a_sql == b_sql && a_params != b_params
}

/// The SQL of a call and its parameters. A literal in the SQL text is part of the SQL.
fn statement(call: &Call) -> Option<(Vec<String>, Vec<Option<&Body>>)> {
    match call {
        Call::Postgres { steps } => {
            // A fresh connection parses a statement that the recorded one had prepared.
            let mut sql: Vec<String> = steps.iter().map(|step| collapse_sql(&step.sql)).collect();
            sql.dedup();
            Some((sql, steps.iter().flat_map(|s| s.params.iter().map(Option::as_ref)).collect()))
        }
        Call::Mysql { sql, params, .. } => {
            Some((vec![collapse_sql(sql)], params.iter().map(Option::as_ref).collect()))
        }
        Call::Mssql { sql, params, .. } => {
            Some((vec![collapse_sql(sql)], params.iter().map(|p| p.value.as_ref()).collect()))
        }
        _ => None,
    }
}
