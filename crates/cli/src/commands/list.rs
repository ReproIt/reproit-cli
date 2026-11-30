//! `reproit list`: the captures in the sink, newest first.

use std::process::ExitCode;

use reproit_record::{Capture, Label};
use serde::Serialize;

use crate::commands::print_json;
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Only failures or only successes.
    #[arg(long, value_parser = ["failure", "success"])]
    pub label: Option<String>,
}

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

impl Row {
    pub fn of(capture: &Capture) -> Row {
        let error = capture.target.outcome.error.as_ref();
        Row {
            id: capture.id.to_string(),
            label: capture.label,
            route: capture.target.name.clone(),
            status: capture.target.outcome.status,
            error: error.map(|e| format!("{} at {}: {}", e.error_type, e.frame, e.message)),
            identity: error.map(reproit_record::ErrorIdentity::key),
            captured_at_ms: capture.captured_at_ms,
            prefix: capture.prefix.len(),
        }
    }
}

fn label_name(label: Label) -> &'static str {
    match label {
        Label::Failure => "failure",
        Label::Success => "success",
    }
}

pub fn rows(project: &Project, label: Option<&str>) -> Result<Vec<Row>, CliError> {
    let captures = sink::stored(project)?;
    let wanted = |c: &&Capture| label.is_none_or(|l| l.eq_ignore_ascii_case(label_name(c.label)));
    Ok(captures.iter().filter(wanted).map(Row::of).collect())
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let rows = rows(&Project::find()?, args.label.as_deref())?;
    if json {
        print_json(&rows);
        return Ok(ExitCode::SUCCESS);
    }
    for row in &rows {
        let (id, label, status, route) = (&row.id, label_name(row.label), row.status, &row.route);
        let error = row.error.as_deref().unwrap_or("");
        println!("{id:<34} {label:<8} {status:>3} {route:<34} {error}");
    }
    println!("{} captures", rows.len());
    Ok(ExitCode::SUCCESS)
}
