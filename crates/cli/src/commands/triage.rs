//! `reproit triage`: groups failures by error identity. With an identity
//! and an option, it sets the group's priority, assignee, or state in
//! `triage/<identity>.json` in the sink.

use std::collections::BTreeMap;
use std::process::ExitCode;

use reproit_record::{Capture, ErrorIdentity, Label};
use serde::{Deserialize, Serialize};

use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, Default)]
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
            println!(
                "{}",
                serde_json::to_string_pretty(&triage).unwrap_or_default()
            );
        } else {
            println!("{identity}: {triage:?}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let groups = groups(&project)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&groups).unwrap_or_default()
        );
        return Ok(ExitCode::SUCCESS);
    }
    for group in &groups {
        let state = group.triage.state.as_deref().unwrap_or("open");
        let priority = group.triage.priority.as_deref().unwrap_or("-");
        let assignee = group.triage.assignee.as_deref().unwrap_or("-");
        println!(
            "{} {:>3}x {state:<7} {priority:<4} {assignee:<12} {} {}",
            group.identity, group.count, group.route, group.error
        );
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
            let entry = by_identity
                .entry(error.key())
                .or_insert_with(|| (error, Vec::new()));
            entry.1.push(capture);
        }
    }
    let mut groups = Vec::new();
    for (identity, (error, captures)) in by_identity {
        let latest = &captures[0];
        groups.push(Group {
            identity: identity.clone(),
            error: format!("{} at {}: {}", error.error_type, error.frame, error.message),
            route: error.route.clone(),
            count: captures.len(),
            latest: latest.id.to_string(),
            latest_at_ms: latest.captured_at_ms,
            triage: read(&store, &identity)?,
        });
    }
    groups.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(b.latest_at_ms.cmp(&a.latest_at_ms))
    });
    Ok(groups)
}

pub fn update(project: &Project, identity: &str, args: &Args) -> Result<Triage, CliError> {
    let valid = identity.len() == 16 && identity.chars().all(|c| c.is_ascii_hexdigit());
    if !valid {
        return Err(CliError::Usage(format!(
            "{identity:?} is not an error identity: see `reproit triage`"
        )));
    }
    let store = project.store()?;
    let mut triage = read(&store, identity)?;
    if let Some(priority) = &args.priority {
        triage.priority = Some(priority.clone());
    }
    if let Some(assignee) = &args.assign {
        triage.assignee = Some(assignee.clone());
    }
    if let Some(state) = &args.state {
        triage.state = Some(state.clone());
    }
    let bytes = serde_json::to_vec_pretty(&triage).unwrap_or_default();
    store
        .put(&format!("triage/{identity}.json"), &bytes)
        .map_err(|e| CliError::Sink(e.to_string()))?;
    Ok(triage)
}

fn read(store: &reproit_engine::sink::Store, identity: &str) -> Result<Triage, CliError> {
    let key = format!("triage/{identity}.json");
    match store.get(&key).map_err(|e| CliError::Sink(e.to_string()))? {
        Some(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| CliError::Sink(format!("{key}: {e}")))
        }
        None => Ok(Triage::default()),
    }
}
