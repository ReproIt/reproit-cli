//! `reproit bugs`: the failure groups in the sink, one per error identity,
//! newest first, with counts and routes. `--captures` lists each capture.
//! A capture that cannot be read stops nothing (decision 302).

use std::collections::BTreeMap;
use std::process::ExitCode;

use reproit_record::{Capture, ErrorIdentity, Label};
use serde::{Deserialize, Serialize};

use crate::commands::print;
use crate::config::Project;
use crate::error::CliError;
use crate::sink::{self, Unreadable};

#[derive(clap::Args, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Args {
    /// List each capture, newest first, in place of the failure groups.
    #[arg(long)]
    pub captures: bool,
    /// With --captures: only failures or only successes.
    #[arg(long, value_parser = ["failure", "success"], requires = "captures")]
    pub label: Option<String>,
}

/// One failure group: the failures of one error identity.
#[derive(Debug, Serialize)]
pub struct Group {
    pub identity: String,
    pub error: String,
    pub route: String,
    pub count: usize,
    pub latest: String,
    pub latest_at_ms: u64,
}

/// One stored capture, as `--captures` lists it.
#[derive(Serialize)]
pub struct Row {
    pub id: String,
    pub label: Label,
    pub route: String,
    pub status: u16,
    pub error: Option<String>,
    pub identity: Option<String>,
    pub captured_at_ms: u64,
    pub prefix: usize,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if args.captures {
        let (rows, unreadable) = rows(&project, args)?;
        let _ = print(json, &rows, |rows| print_rows(rows));
        return Ok(name_unreadable(&unreadable));
    }
    let (groups, unreadable) = groups(&project)?;
    let _ = print(json, &groups, |groups| {
        for group in groups {
            let (id, route, error) = (&group.identity, &group.route, &group.error);
            println!("{id} {:>3}x {route} {error}", group.count);
        }
        let count = groups.len();
        println!("{count} bugs. Run `reproit fix <identity>` to see what separates them.");
    });
    Ok(name_unreadable(&unreadable))
}

/// One line on stderr for each object that cannot be read, so the JSON on
/// stdout stays one value. Exit code 2 when there is one.
pub fn name_unreadable(unreadable: &[Unreadable]) -> ExitCode {
    for object in unreadable {
        eprintln!("error: {}", object.line());
    }
    ExitCode::from(if unreadable.is_empty() { 0 } else { 2 })
}

fn print_rows(rows: &[Row]) {
    for row in rows {
        let (id, label, status, route) = (&row.id, row.label.as_str(), row.status, &row.route);
        let error = row.error.as_deref().unwrap_or("");
        println!("{id:<34} {label:<8} {status:>3} {route:<34} {error}");
    }
    println!("{} captures", rows.len());
}

/// Failure groups, the one with the newest failure first.
pub fn groups(project: &Project) -> Result<(Vec<Group>, Vec<Unreadable>), CliError> {
    // Captures come newest first, so the first one of each group is the latest.
    let mut found: BTreeMap<String, (ErrorIdentity, Vec<Capture>)> = BTreeMap::new();
    let stored = sink::stored(project)?;
    for capture in stored
        .captures
        .into_iter()
        .filter(|c| c.label == Label::Failure)
    {
        if let Some(error) = capture.target.outcome.error.clone() {
            let group = found.entry(error.key()).or_insert((error, Vec::new()));
            group.1.push(capture);
        }
    }
    let group = |(identity, (error, captures)): (String, (ErrorIdentity, Vec<Capture>))| Group {
        error: super::masked(&error.describe()),
        route: super::masked(&error.route),
        count: captures.len(),
        latest: captures[0].id.to_string(),
        latest_at_ms: captures[0].captured_at_ms,
        identity,
    };
    let mut groups: Vec<Group> = found.into_iter().map(group).collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.latest_at_ms));
    Ok((groups, stored.unreadable))
}

pub fn rows(project: &Project, args: &Args) -> Result<(Vec<Row>, Vec<Unreadable>), CliError> {
    let (stored, label) = (sink::stored(project)?, args.label.as_deref());
    let wanted = |c: &&Capture| label.is_none_or(|l| l.eq_ignore_ascii_case(c.label.as_str()));
    let rows = stored.captures.iter().filter(wanted).map(row).collect();
    Ok((rows, stored.unreadable))
}

fn row(capture: &Capture) -> Row {
    let error = capture.target.outcome.error.as_ref();
    Row {
        id: capture.id.to_string(),
        label: capture.label,
        route: super::masked(&capture.target.name),
        status: capture.target.outcome.status,
        error: error.map(|e| super::masked(&e.describe())),
        identity: error.map(ErrorIdentity::key),
        captured_at_ms: capture.captured_at_ms,
        prefix: capture.prefix.len(),
    }
}
