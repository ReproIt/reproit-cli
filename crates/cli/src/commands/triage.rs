//! `reproit triage`: groups failures by error identity. With an identity
//! and an option, it sets the group's priority, assignee, or state in
//! `triage/<identity>.json` in the sink.

use std::collections::{BTreeMap, HashSet};
use std::process::ExitCode;

use reproit_engine::sink::Store;
use reproit_record::{Capture, ErrorIdentity, Label};
use serde::{Deserialize, Serialize};

use crate::commands::{print_json, prune};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, Default, Deserialize)]
pub struct Args {
    /// The error identity to update. Without it, triage lists the groups.
    pub identity: Option<String>,
    #[arg(long)]
    pub priority: Option<String>,
    #[arg(long)]
    pub assign: Option<String>,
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
        if json {
            print_json(&triage);
        } else {
            println!("{identity}: {triage:?}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let groups = groups(&project)?;
    if json {
        print_json(&groups);
        return Ok(ExitCode::SUCCESS);
    }
    for group in &groups {
        let state = group.triage.state.as_deref().unwrap_or("open");
        let priority = group.triage.priority.as_deref().unwrap_or("-");
        let assignee = group.triage.assignee.as_deref().unwrap_or("-");
        let (identity, count, route, error) =
            (&group.identity, group.count, &group.route, &group.error);
        println!("{identity} {count:>3}x {state:<7} {priority:<4} {assignee:<12} {route} {error}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Failure groups, the largest first.
pub fn groups(project: &Project) -> Result<Vec<Group>, CliError> {
    let store = project.store()?;
    // Captures come newest first, so the first one of each group is the latest.
    let mut by_identity: BTreeMap<String, (ErrorIdentity, Vec<Capture>)> = BTreeMap::new();
    for capture in sink::stored(project)? {
        if capture.label != Label::Failure {
            continue;
        }
        if let Some(error) = capture.target.outcome.error.clone() {
            by_identity
                .entry(error.key())
                .or_insert_with(|| (error, Vec::new()))
                .1
                .push(capture);
        }
    }
    let mut groups = Vec::new();
    for (identity, (error, captures)) in by_identity {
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
    groups.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(b.latest_at_ms.cmp(&a.latest_at_ms))
    });
    Ok(groups)
}

/// An error identity is `ErrorIdentity::key()`: 16 hex characters.
pub fn is_identity(text: &str) -> bool {
    text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn update(project: &Project, identity: &str, args: &Args) -> Result<Triage, CliError> {
    if !is_identity(identity) {
        return Err(CliError::Usage(format!(
            "{identity:?} is not an error identity: see `reproit triage`"
        )));
    }
    let store = project.store()?;
    let mut triage = read(&store, identity)?;
    for (slot, given) in [
        (&mut triage.priority, &args.priority),
        (&mut triage.assignee, &args.assign),
        (&mut triage.state, &args.state),
    ] {
        if given.is_some() {
            slot.clone_from(given);
        }
    }
    let bytes = serde_json::to_vec_pretty(&triage).unwrap_or_default();
    store.put(&format!("triage/{identity}.json"), &bytes)?;
    // The item references the group's captures, so no retention rule may
    // expire them.
    prune::sweep(&store, &HashSet::from([identity.to_owned()]), None)?;
    Ok(triage)
}

fn read(store: &Store, identity: &str) -> Result<Triage, CliError> {
    let key = format!("triage/{identity}.json");
    match store.get(&key)? {
        Some(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| CliError::Sink(format!("{key}: {e}")))
        }
        None => Ok(Triage::default()),
    }
}
