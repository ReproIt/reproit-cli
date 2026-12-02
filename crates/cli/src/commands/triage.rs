//! `reproit triage`: groups failures by error identity. With an identity
//! and an option, it sets the group's priority, assignee, or state in
//! `triage/<identity>.json` in the sink.

use std::collections::BTreeMap;
use std::process::ExitCode;

use reproit_engine::sink::Store;
use reproit_record::{Capture, ErrorIdentity, Label};
use serde::{Deserialize, Serialize};

use crate::commands::{print, prune};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, Default, Deserialize)]
pub struct Args {
    /// The error identity to update. Without it, triage lists the groups.
    pub identity: Option<String>,
    /// Any label, for example `high`.
    #[arg(long)]
    pub priority: Option<String>,
    /// Who works on the group.
    #[arg(long)]
    pub assign: Option<String>,
    /// The state of the group.
    #[arg(long, value_parser = ["open", "fixed", "ignored"])]
    pub state: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Triage {
    pub priority: Option<String>,
    pub assignee: Option<String>,
    pub state: Option<String>,
}

impl Triage {
    /// Whether the group keeps its captures from expiring: it is open. An
    /// unknown state keeps them, so no capture is deleted by mistake.
    pub fn holds_captures(&self) -> bool {
        !matches!(self.state.as_deref(), Some("fixed" | "ignored"))
    }
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub identity: String,
    pub error: String,
    pub route: String,
    pub count: usize,
    pub latest: String,
    pub latest_at_ms: u64,
    pub triage: Triage,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if let Some(identity) = &args.identity {
        let triage = update(&project, identity, args)?;
        let line = sentence(identity, &triage);
        return Ok(print(json, &triage, |_| println!("{line}")));
    }
    Ok(print(json, &groups(&project)?, |groups| {
        for group in groups {
            let state = group.triage.state.as_deref().unwrap_or("open");
            let priority = group.triage.priority.as_deref().unwrap_or("-");
            let assignee = group.triage.assignee.as_deref().unwrap_or("-");
            let (id, count, route, error) =
                (&group.identity, group.count, &group.route, &group.error);
            println!("{id} {count:>3}x {state:<7} {priority:<4} {assignee:<12} {route} {error}");
        }
    }))
}

/// Failure groups, the largest first.
pub fn groups(project: &Project) -> Result<Vec<Group>, CliError> {
    let store = project.store()?;
    // Captures come newest first, so the first one of each group is the latest.
    let mut found: BTreeMap<String, (ErrorIdentity, Vec<Capture>)> = BTreeMap::new();
    let stored = sink::stored(project)?;
    for capture in stored.into_iter().filter(|c| c.label == Label::Failure) {
        if let Some(error) = capture.target.outcome.error.clone() {
            let group = found.entry(error.key()).or_insert((error, Vec::new()));
            group.1.push(capture);
        }
    }
    let mut groups = Vec::new();
    for (identity, (error, captures)) in found {
        let latest = &captures[0];
        groups.push(Group {
            error: format!("{} at {}: {}", error.error_type, error.frame, error.message),
            route: error.route.clone(),
            count: captures.len(),
            latest: latest.id.to_string(),
            latest_at_ms: latest.captured_at_ms,
            triage: read(&store, &identity)?,
            identity,
        });
    }
    groups.sort_by_key(|group| std::cmp::Reverse((group.count, group.latest_at_ms)));
    Ok(groups)
}

fn sentence(identity: &str, triage: &Triage) -> String {
    let state = triage.state.as_deref().unwrap_or("open");
    let priority = triage.priority.as_deref().unwrap_or("none");
    let assignee = triage.assignee.as_deref().unwrap_or("nobody");
    format!("{identity} is {state}, priority {priority}, assigned to {assignee}.")
}

/// An error identity is `ErrorIdentity::key()`: 16 hex characters.
pub fn is_identity(text: &str) -> bool {
    text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn update(project: &Project, identity: &str, args: &Args) -> Result<Triage, CliError> {
    if !is_identity(identity) {
        let message = format!("{identity:?} is not an error identity: see `reproit triage`");
        return Err(CliError::Usage(message));
    }
    let store = project.store()?;
    let mut triage = read(&store, identity)?;
    triage.priority = args.priority.clone().or(triage.priority);
    triage.assignee = args.assign.clone().or(triage.assignee);
    triage.state = args.state.clone().or(triage.state);
    let bytes = serde_json::to_vec_pretty(&triage).unwrap_or_default();
    store.put(&format!("triage/{identity}.json"), &bytes)?;
    // An open group keeps its captures out of the retention rules, and a
    // fixed or ignored one gives them back.
    let open = prune::open_groups(&store)?;
    prune::sweep(&store, &open, None, &mut sink::Keys::default())?;
    Ok(triage)
}

pub(crate) fn read(store: &Store, identity: &str) -> Result<Triage, CliError> {
    let key = format!("triage/{identity}.json");
    let Some(bytes) = store.get(&key)? else {
        return Ok(Triage::default());
    };
    serde_json::from_slice(&bytes).map_err(|e| CliError::Sink(format!("{key}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_prints_a_sentence() {
        let mut triage = Triage {
            priority: Some("high".into()),
            ..Triage::default()
        };
        let id = "0123456789abcdef";
        let line = "0123456789abcdef is open, priority high, assigned to nobody.";
        assert_eq!(sentence(id, &triage), line);
        triage.assignee = Some("ana".into());
        triage.state = Some("fixed".into());
        let line = "0123456789abcdef is fixed, priority high, assigned to ana.";
        assert_eq!(sentence(id, &triage), line);
    }
}
