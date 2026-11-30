//! `reproit list`: the captures in the sink, newest first.

use std::process::ExitCode;

use reproit_record::{Capture, Label};
use serde::Serialize;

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

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let rows: Vec<Row> = sink::stored(&project)?
        .iter()
        .filter(|capture| match args.label.as_deref() {
            Some("failure") => capture.label == Label::Failure,
            Some("success") => capture.label == Label::Success,
            _ => true,
        })
        .map(Row::of)
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_default()
        );
        return Ok(ExitCode::SUCCESS);
    }
    for row in &rows {
        let label = match row.label {
            Label::Failure => "failure",
            Label::Success => "success",
        };
        let error = row.error.as_deref().unwrap_or("");
        println!(
            "{:<34} {label:<8} {:>3} {:<34} {error}",
            row.id, row.status, row.route
        );
    }
    println!("{} captures", rows.len());
    Ok(ExitCode::SUCCESS)
}
