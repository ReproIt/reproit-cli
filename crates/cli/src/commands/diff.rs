//! `reproit diff`: what is different about failing requests. A capture ID
//! compares one failure with the closest success of its route. An error
//! identity compares all its failures with the successes of their route.

use std::process::ExitCode;

use reproit_engine::diff::{Diff, DiffError, diff_failure, diff_identity};
use reproit_record::CaptureId;

use crate::commands::{print_json, triage};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, serde::Deserialize)]
pub struct Args {
    /// A failure capture ID or unique prefix, or an error identity from `reproit triage`.
    pub target: String,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let diff = diff(&Project::find()?, args)?;
    if json {
        print_json(&diff);
        return Ok(ExitCode::SUCCESS);
    }
    println!("failures:  {}", diff.failures.join(", "));
    println!("successes: {}", diff.successes.join(", "));
    for difference in &diff.differences {
        println!("  {difference}");
    }
    match (diff.differences.len(), diff.omitted) {
        (0, _) => println!("no field separates the failures from the successes"),
        (_, 0) => {}
        (_, omitted) => println!("  {omitted} more differences are not shown"),
    }
    Ok(ExitCode::SUCCESS)
}

pub fn diff(project: &Project, args: &Args) -> Result<Diff, CliError> {
    let target = args.target.as_str();
    let usage = |error: DiffError| CliError::Usage(error.to_string());
    if triage::is_identity(target) {
        let captures = sink::stored(project)?;
        return diff_identity(&target.to_ascii_lowercase(), &captures).map_err(usage);
    }
    let id = CaptureId::try_from(target.to_owned()).map_err(CliError::Usage)?;
    let (failure, _) = sink::load(project, id.as_str())?;
    diff_failure(&failure, &sink::stored(project)?).map_err(usage)
}
