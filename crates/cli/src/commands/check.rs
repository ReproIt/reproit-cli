//! `reproit check`: replays kept checks (or the given captures) and compares
//! each outcome with the expected one. It fails when a verdict is
//! `diverged` or in `[check] block`, or when a check stayed `stale` for too
//! many commits.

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
prints the `reproit port <id> --answer <call_key> <file>` command that fills it in.";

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
    /// The calls answered with `port --answer`: what the verdict assumes.
    pub answered: Vec<String>,
    /// The call where replay stopped, when it had no recording.
    pub stopped_at: Option<Stop>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let captures = selected(&project, &args.ids)?;
    let replay = args.replay.prepare(&project)?;
    // Text shows each result as soon as it is ready, JSON all at the end.
    let show: fn(&CheckResult) = if json { |_| {} } else { print_result };
    let mut results = Vec::new();
    for (capture, source) in &captures {
        results.push(check_one(&replay, capture, source, args.seeded).inspect(show)?);
    }
    let failed = results.iter().filter(|result| result.blocks).count();
    let _ = print(json, &results, |all| {
        println!("{} checked, {failed} failed", all.len());
    });
    Ok(ExitCode::from(u8::from(failed > 0)))
}

pub fn check_one(
    replay: &Replay,
    capture: &Capture,
    source: &Source,
    force_seeded: bool,
) -> Result<CheckResult, CliError> {
    let (end, comparison, seeded) = decide(replay, capture, force_seeded)?;
    let port = answer::port_command(capture.id.as_str(), replay.sandbox);
    let stopped_at = Stop::of(end.as_ref(), comparison.verdict, capture, &port);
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
pub fn decide(replay: &Replay, capture: &Capture, force_seeded: bool) -> Result<Decided, CliError> {
    if !force_seeded {
        let (end, comparison, at_state) = replay.run(capture, None)?;
        if !at_state {
            return Ok((Some(end), comparison, false));
        }
    }
    let (end, comparison) = seeded::check(replay, capture)?;
    Ok((end, comparison, true))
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
