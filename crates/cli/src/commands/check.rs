//! `reproit check`: replays kept checks (or the given captures) and compares
//! each outcome with the expected one. It fails when a verdict is in
//! `[check] block`, or when a check stayed `stale` for too many commits.

use std::path::Path;
use std::process::{Command, ExitCode};

use reproit_engine::compare::{Comparison, compare};
use reproit_record::limits::STALE_COMMITS;
use reproit_record::{Capture, Label, Verdict};
use serde::Serialize;

use crate::app::{self, ReplayFlags, ReplayOptions};
use crate::commands::print_json;
use crate::config::Project;
use crate::error::CliError;
use crate::seeded;
use crate::sink::{self, Source};

#[derive(clap::Args, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Args {
    /// Capture or kept check IDs. Without IDs, every kept check runs.
    pub ids: Vec<String>,
    /// Run seeded replay at once: a temporary database with the recorded
    /// rows. Without it, seeded replay runs when strict replay diverges at a
    /// database or cache call.
    #[arg(long)]
    pub seeded: bool,
    #[command(flatten)]
    #[serde(skip)]
    pub replay: ReplayFlags,
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub id: String,
    pub label: Label,
    pub route: String,
    pub verdict: Verdict,
    pub detail: String,
    pub sandboxed: bool,
    /// The verdict comes from seeded replay against a real database.
    pub seeded: bool,
    pub blocks: bool,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let captures = selected(&project, &args.ids)?;
    let options = args.replay.prepare(&project)?;
    let mut results = Vec::new();
    for (capture, source) in &captures {
        let result = check_one(&project, capture, source, &options, args.seeded)?;
        if !json {
            print_result(&result);
        }
        results.push(result);
    }
    let failed = results.iter().filter(|result| result.blocks).count();
    if json {
        print_json(&results);
    } else {
        println!("{} checked, {failed} failed", results.len());
    }
    Ok(ExitCode::from(u8::from(failed > 0)))
}

pub fn check_one(
    project: &Project,
    capture: &Capture,
    source: &Source,
    options: &ReplayOptions,
    force_seeded: bool,
) -> Result<CheckResult, CliError> {
    let (comparison, seeded) = if force_seeded {
        (seeded::check(project, capture, options)?, true)
    } else {
        let (end, at_state) = app::replay_with(project, capture, options, None)?;
        let comparison = compare(capture, &end, &project.config.compare.ignore);
        // A changed database or cache call: seeded replay can still decide.
        // This holds for any strict verdict. A changed write in the prefix
        // (a cache delete) leaves the target reading recorded state that the
        // current code no longer makes, so even `still_fails` can be wrong.
        if at_state {
            (seeded::check(project, capture, options)?, true)
        } else {
            (comparison, false)
        }
    };
    let blocks = blocks(project, &comparison, source);
    Ok(CheckResult {
        id: capture.id.to_string(),
        label: capture.label,
        route: capture.target.name.clone(),
        verdict: comparison.verdict,
        detail: comparison.detail,
        sandboxed: options.sandbox,
        seeded,
        blocks,
    })
}

fn blocks(project: &Project, comparison: &Comparison, source: &Source) -> bool {
    if project.config.check.block.contains(&comparison.verdict) {
        return true;
    }
    match (comparison.verdict, source) {
        (Verdict::Stale, Source::Kept(path)) => {
            commits_since_change(&project.root, path).is_some_and(|commits| commits > STALE_COMMITS)
        }
        _ => false,
    }
}

/// Commits since the kept file last changed. A check that stays stale this
/// long must be ported or removed.
fn commits_since_change(root: &Path, path: &Path) -> Option<u32> {
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        output.status.success().then_some(text)
    };
    let file = path.to_str()?;
    let last = git(&["log", "-1", "--format=%H", "--", file]).filter(|sha| !sha.is_empty())?;
    git(&["rev-list", "--count", &format!("{last}..HEAD")])?
        .parse()
        .ok()
}

pub fn selected(project: &Project, ids: &[String]) -> Result<Vec<(Capture, Source)>, CliError> {
    if ids.is_empty() {
        let kept = sink::kept(project)?.into_iter();
        return Ok(kept
            .map(|(path, capture)| (capture, Source::Kept(path)))
            .collect());
    }
    ids.iter().map(|id| sink::load(project, id)).collect()
}

fn print_result(result: &CheckResult) {
    let mark = if result.blocks { "FAIL" } else { "ok" };
    let sandbox = if result.sandboxed {
        ""
    } else {
        " (unsandboxed)"
    };
    let seeded = if result.seeded { " (seeded)" } else { "" };
    let verdict = format!("{}{seeded}", result.verdict.as_str());
    let (id, route) = (&result.id, &result.route);
    println!("{mark:<4} {verdict:<18} {id:<34} {route}{sandbox}");
    if !result.detail.is_empty() && result.verdict != Verdict::Same {
        for line in result.detail.lines() {
            println!("       {line}");
        }
    }
}
