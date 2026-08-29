use std::{env, fs, io, path::Path, process::ExitCode};

use reproit_core::canonical;
use reproit_fuzzer::{
    campaign::CampaignFile,
    case_plan::CaseStore,
    coordinator::{CampaignLaunch, CloudCaseReporter, run_campaign},
    runner::Cancellation,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = env::args_os().skip(1);
    let operation = arguments.next().ok_or("The operation is required.")?;
    let path = arguments.next().ok_or("The campaign path is required.")?;
    if arguments.next().is_some() {
        return Err("The command has too many arguments.".into());
    }
    let path = Path::new(&path);
    let text = fs::read_to_string(path)?;
    let campaign = CampaignFile::parse(&text)?;
    let workspace = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let request = campaign.create_request(workspace)?;
    CaseStore::load(workspace, &campaign)?;
    match operation.to_str() {
        Some("validate") => {
            println!("The campaign is valid.");
            Ok(())
        }
        Some("describe") => {
            println!(
                "{}",
                String::from_utf8(canonical::canonical_bytes(&request)?)?
            );
            Ok(())
        }
        Some("run") => {
            let launch = CampaignLaunch::read(io::stdin().lock())?;
            let mut reporter = CloudCaseReporter::new(&launch)?;
            let summary = run_campaign(
                workspace,
                campaign,
                &launch,
                &mut reporter,
                &Cancellation::default(),
            )?;
            println!(
                "Campaign complete: {} cases reported, {} findings.",
                summary.cases_reported, summary.cases_found
            );
            Ok(())
        }
        _ => Err("The operation must be validate, describe, or run.".into()),
    }
}
