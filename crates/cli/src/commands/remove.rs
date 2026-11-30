//! `reproit remove`: deletes a kept check, a raw capture in the sink, or
//! both. Removing a kept check needs a reason, which the user puts in the
//! commit. Removing a raw capture also serves deletion on request.

use std::process::ExitCode;

use serde::Serialize;

use crate::config::Project;
use crate::error::CliError;

#[derive(clap::Args, Debug)]
pub struct Args {
    pub id: String,
    /// Why a kept check goes. Required for a kept check.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RemoveReport {
    pub id: String,
    pub kept: bool,
    pub capture: bool,
    pub reason: Option<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let report = remove_one(&project, &args.id, args.reason.as_deref())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        if report.kept {
            println!(
                "removed kept check {} ({})",
                report.id,
                report.reason.as_deref().unwrap_or("")
            );
        }
        if report.capture {
            println!("removed capture {} from the sink", report.id);
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn remove_one(
    project: &Project,
    id: &str,
    reason: Option<&str>,
) -> Result<RemoveReport, CliError> {
    reproit_record::CaptureId::try_from(id.to_owned()).map_err(CliError::Usage)?;
    let kept_path = project.kept_path(id);
    let kept = kept_path.is_file();
    if kept && reason.is_none_or(|r| r.trim().is_empty()) {
        return Err(CliError::Usage(format!(
            "{id} is a kept check: give --reason"
        )));
    }
    let store = project.store()?;
    let key = format!("captures/{id}.json");
    let stored = store
        .get(&key)
        .map_err(|e| CliError::Sink(e.to_string()))?
        .is_some();
    if !kept && !stored {
        return Err(CliError::Capture {
            id: id.to_owned(),
            reason: "not found in reproit/kept/ or the sink".into(),
        });
    }
    if kept {
        std::fs::remove_file(&kept_path)
            .map_err(|e| CliError::io(&kept_path.display().to_string(), &e))?;
    }
    if stored {
        store
            .delete(&key)
            .map_err(|e| CliError::Sink(e.to_string()))?;
    }
    Ok(RemoveReport {
        id: id.to_owned(),
        kept,
        capture: stored,
        reason: reason.map(str::to_owned),
    })
}
