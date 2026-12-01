//! `reproit remove`: deletes a kept check, a raw capture in the sink, or
//! both. Removing a kept check needs a reason, which the user puts in the
//! commit. Removing a raw capture also serves deletion on request.

use std::process::ExitCode;

use serde::Serialize;

use crate::commands::print_json;
use crate::config::Project;
use crate::error::CliError;

#[derive(clap::Args, Debug, serde::Deserialize)]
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
    let report = remove_one(&Project::find()?, args)?;
    if json {
        print_json(&report);
        return Ok(ExitCode::SUCCESS);
    }
    if report.kept {
        let reason = report.reason.as_deref().unwrap_or("");
        println!("removed kept check {} ({reason})", report.id);
    }
    if report.capture {
        println!("removed capture {} from the sink", report.id);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn remove_one(project: &Project, args: &Args) -> Result<RemoveReport, CliError> {
    let (id, reason) = (args.id.as_str(), args.reason.as_deref());
    reproit_record::CaptureId::try_from(id.to_owned()).map_err(CliError::Usage)?;
    let kept_path = project.kept_path(id);
    let kept = kept_path.is_file();
    if kept && reason.is_none_or(|r| r.trim().is_empty()) {
        return Err(CliError::Usage(format!(
            "{id} is a kept check: give --reason"
        )));
    }
    let store = project.store()?;
    let key = crate::sink::stored_key(&store, id)?.map(|(key, _)| key);
    let stored = key.is_some();
    if !kept && !stored {
        return Err(CliError::capture(
            id,
            "not found in reproit/kept/ or the sink",
        ));
    }
    if kept {
        std::fs::remove_file(&kept_path).map_err(|e| CliError::io(kept_path.display(), &e))?;
    }
    if let Some(key) = key {
        store.delete(&key)?;
    }
    Ok(RemoveReport {
        id: id.to_owned(),
        kept,
        capture: stored,
        reason: reason.map(str::to_owned),
    })
}
