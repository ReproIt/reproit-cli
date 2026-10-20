use std::{env, fs, io, path::Path, process::ExitCode};

use reproit_core::canonical;
use reproit_fuzzer::{
    campaign::{CampaignFile, TargetEnvironment},
    case_plan::CaseStore,
    coordinator::{CampaignLaunch, LocalCaseReporter, run_campaign},
    runner::Cancellation,
    search,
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
            if campaign.search.engine != search::SearchEngine::BuiltIn {
                return run_external_search(workspace, &campaign);
            }
            let launch = CampaignLaunch::read(io::stdin().lock())?;
            let mut reporter = LocalCaseReporter;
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
        Some("search") => run_external_search(workspace, &campaign),
        _ => Err("The operation must be validate, describe, run, or search.".into()),
    }
}

fn run_external_search(
    workspace: &Path,
    campaign: &CampaignFile,
) -> Result<(), Box<dyn std::error::Error>> {
    let limits = campaign.execution_limits();
    let launch = if campaign.target_environment == TargetEnvironment::Production {
        Some(CampaignLaunch::read(io::stdin().lock())?)
    } else {
        None
    };
    let authorization = launch
        .as_ref()
        .and_then(|launch| launch.production_authorization.as_deref());
    let result = search::run(workspace, campaign, &limits, authorization)?
        .ok_or("The campaign uses the built-in search engine.")?;
    println!(
        "Search complete: {} findings, status {}, elapsed {} ms, executions {:?}, coverage edges {:?}.",
        result.findings.len(),
        result.status,
        result.stats.elapsed_millis,
        result.stats.executions,
        result.stats.coverage_edges,
    );
    Ok(())
}
