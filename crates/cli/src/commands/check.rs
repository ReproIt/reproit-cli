//! `reproit check`: replays kept checks (or the given captures) and compares
//! each outcome with the expected one. It fails when a verdict is
//! `diverged` or in `[check] block`, or when a check stayed `stale` for too
//! many commits. A check that cannot run gets an error, and the others run.

use std::path::Path;
use std::process::{Command, ExitCode};

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_record::limits::STALE_COMMITS;
use reproit_record::{Capture, Label, Verdict};
use serde::Serialize;

use crate::answer::{self, Stop};
use crate::app::{Replay, ReplayFlags};
use crate::commands::print;
use crate::config::Project;
use crate::error::CliError;
use crate::seeded;
use crate::sink::{self, Source};

/// The end of `reproit check --help`.
pub const FAILS: &str = "Check fails (exit code 1) when a verdict is `diverged`, or when a \
verdict is in `[check] block` in reproit.toml. The default list is `still_fails`, \
`different_failure`, and `changed`. `diverged` always fails, whatever the list says: replay \
met a call with no recording, so the result proves nothing. The output names the call and \
prints the `reproit keep <id> --answer <call_key> <file>` command that fills it in. A check \
that cannot run (seeded replay with no Docker or Podman and no [seeded] binaries) gets an \
error in place of a verdict. The other checks still run, and check exits with code 2.";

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
    /// The calls answered with `--answer`: what the verdict assumes.
    pub answered: Vec<String>,
    /// The call where replay stopped, when it had no recording.
    pub stopped_at: Option<Stop>,
}

/// A check that could not run: its replay stopped with an error, so it has
/// no verdict. It always blocks, because an unproven result never passes
/// (decision 178).
#[derive(Clone, Debug, Serialize)]
pub struct CheckError {
    pub id: String,
    pub label: Label,
    pub route: String,
    pub error: String,
}

/// The result of one check: a verdict, or the error that stopped it. One
/// check that cannot run (seeded replay with no Docker in CI) does not stop
/// the others (decision 186).
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Checked {
    Verdict(CheckResult),
    Error(CheckError),
}

impl Checked {
    pub fn of(result: Result<CheckResult, CliError>, capture: &Capture) -> Checked {
        match result {
            Ok(result) => Checked::Verdict(result),
            Err(error) => Checked::Error(CheckError {
                id: capture.id.to_string(),
                label: capture.label,
                route: capture.target.name.clone(),
                error: error.to_string(),
            }),
        }
    }
}

/// Exit code 1 when a verdict blocks, and 2 when a check could not run.
pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let captures = selected(&project, &args.ids)?;
    let replay = args.replay.prepare(&project)?;
    // Text shows each result as soon as it is ready, JSON all at the end.
    let show: fn(&Checked) = if json { |_| {} } else { print_checked };
    let mut results = Vec::new();
    for (capture, source) in &captures {
        let checked = check_one(&replay, capture, source, args.seeded);
        results.push(Checked::of(checked, capture));
        show(&results[results.len() - 1]);
    }
    let errors = results
        .iter()
        .filter(|r| matches!(r, Checked::Error(_)))
        .count();
    let failed = results
        .iter()
        .filter(|r| matches!(r, Checked::Verdict(v) if v.blocks))
        .count();
    let _ = print(json, &results, |all| match errors {
        0 => println!("{} checked, {failed} failed", all.len()),
        _ => println!(
            "{} checked, {failed} failed, {errors} could not run",
            all.len()
        ),
    });
    let code = match (errors, failed) {
        (0, 0) => 0,
        (0, _) => 1,
        _ => 2,
    };
    Ok(ExitCode::from(code))
}

pub fn check_one(
    replay: &Replay,
    capture: &Capture,
    source: &Source,
    force_seeded: bool,
) -> Result<CheckResult, CliError> {
    let (end, comparison, seeded) = decide(replay, capture, force_seeded)?;
    let command = answer::command("keep", capture.id.as_str(), replay.sandbox);
    let stopped_at = Stop::of(end.as_ref(), comparison.verdict, capture, &command);
    Ok(CheckResult {
        id: capture.id.to_string(),
        label: capture.label,
        route: capture.target.name.clone(),
        blocks: blocks(replay.project, comparison.verdict, source),
        verdict: comparison.verdict,
        detail: comparison.detail,
        sandboxed: replay.sandbox,
        seeded,
        answered: answer::answered(capture),
        stopped_at,
    })
}

/// The end of the deciding replay, its comparison, and whether it was seeded.
pub type Decided = (Option<ReplayEnd>, Comparison, bool);

/// The replay that decides a capture: strict replay, or seeded replay when a
/// database or cache call changed, for any strict verdict. A changed write in
/// the prefix (a cache delete) leaves the target reading recorded state that
/// the current code no longer makes, so even `still_fails` can be wrong.
/// A changed call of a system with no seed part cannot be seeded.
pub fn decide(replay: &Replay, capture: &Capture, force_seeded: bool) -> Result<Decided, CliError> {
    if !force_seeded {
        let (end, comparison, at_state) = replay.run(capture, None)?;
        if !at_state {
            return Ok((Some(end), comparison, false));
        }
        if let Some(comparison) = unseedable(&end) {
            return Ok((Some(end), comparison, true));
        }
    }
    let (end, comparison) = seeded::check(replay, capture)?;
    Ok((end, comparison, true))
}

/// `unsupported` when strict replay stopped at a call of a system that has
/// no seed part: seeded replay cannot run that call live.
fn unseedable(end: &ReplayEnd) -> Option<Comparison> {
    let call = &end.unrecorded()?.call;
    let (system, ..) = call.statement().filter(|_| !call.runs_seeded())?;
    let detail = format!("a {system} call changed, and seeded replay cannot seed {system}");
    let verdict = Verdict::Unsupported;
    Some(Comparison { verdict, detail })
}

/// `diverged` and `incomplete` always block, whatever `[check] block` says:
/// an unproven result must never pass (decision 178).
fn blocks(project: &Project, verdict: Verdict, source: &Source) -> bool {
    let stale = |path| commits_since_change(&project.root, path).is_some_and(|c| c > STALE_COMMITS);
    matches!(verdict, Verdict::Diverged | Verdict::Incomplete)
        || project.config.check.block.contains(&verdict)
        || matches!(source, Source::Kept(path) if verdict == Verdict::Stale && stale(path))
}

/// Commits since the kept file last changed. A check that stays stale this
/// long must be ported or removed.
fn commits_since_change(root: &Path, path: &Path) -> Option<u32> {
    let git = |args: &[&str]| {
        let output = Command::new("git").args(args).current_dir(root).output();
        let output = output.ok().filter(|output| output.status.success())?;
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let file = path.to_str()?;
    let last = git(&["log", "-1", "--format=%H", "--", file]).filter(|sha| !sha.is_empty())?;
    let count = git(&["rev-list", "--count", &format!("{last}..HEAD")])?;
    count.parse().ok()
}

pub fn selected(project: &Project, ids: &[String]) -> Result<Vec<(Capture, Source)>, CliError> {
    if ids.is_empty() {
        let checks = sink::kept(project)?.into_iter();
        let kept = |(path, capture)| (capture, Source::Kept(path));
        return Ok(checks.map(kept).collect());
    }
    ids.iter().map(|id| sink::load(project, id)).collect()
}

fn print_checked(checked: &Checked) {
    match checked {
        Checked::Verdict(result) => print_result(result),
        Checked::Error(error) => {
            let (id, route) = (&error.id, &error.route);
            println!("FAIL {:<18} {id:<34} {route}", "error");
            for line in error.error.lines() {
                println!("       {line}");
            }
        }
    }
}

fn print_result(result: &CheckResult) {
    let mark = if result.blocks { "FAIL" } else { "ok" };
    let sandbox = sandbox_label(result.sandboxed);
    let verdict = answer::verdict_text(result.verdict, result.seeded, &result.answered);
    let (id, route) = (&result.id, &result.route);
    println!("{mark:<4} {verdict:<18} {id:<34} {route}{sandbox}");
    if result.verdict != Verdict::Same {
        let stop = result.stopped_at.iter().flat_map(Stop::lines);
        for line in result.detail.lines().map(str::to_owned).chain(stop) {
            println!("       {line}");
        }
    }
}

pub fn sandbox_label(sandboxed: bool) -> &'static str {
    if sandboxed { "" } else { " (unsandboxed)" }
}

#[cfg(test)]
mod tests {
    use reproit_engine::serve::{Divergence, Unrecorded};
    use reproit_record::{Call, OperationId, System};

    use super::*;

    fn stopped_at(system: System) -> ReplayEnd {
        let call = Call::Database {
            system,
            sql: "SELECT 1".into(),
            params: Vec::new(),
        };
        let unrecorded = Unrecorded {
            operation: OperationId::startup(),
            call,
            table: None,
        };
        let (reason, unrecorded) = ("changed".into(), Some(unrecorded));
        ReplayEnd::Diverged(Divergence { reason, unrecorded })
    }

    #[test]
    fn a_changed_call_of_a_system_with_no_seed_part_is_unsupported_seeded() {
        let found = unseedable(&stopped_at(System::Mysql)).unwrap();
        assert_eq!(found.verdict, Verdict::Unsupported);
        assert!(
            found.detail.contains("cannot seed mysql"),
            "{}",
            found.detail
        );
        assert_eq!(unseedable(&stopped_at(System::Postgres)), None);
    }
}
