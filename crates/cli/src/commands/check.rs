//! `reproit check`: replays kept checks (or the given captures) and compares
//! each outcome with the expected one. A check that cannot run gets an
//! error, and the others run.

use std::path::Path;
use std::process::{Command, ExitCode};

use reproit_engine::compare::{self, Comparison, ReplayEnd};
use reproit_record::limits::STALE_COMMITS;
use reproit_record::{Capture, Label, Verdict};
use serde::Serialize;

use crate::answer::{self, Stop};
use crate::app::{Replay, ReplayFlags};
use crate::commands::{bugs, print};
use crate::config::Project;
use crate::error::CliError;
use crate::proof;
use crate::seeded;
use crate::sink::{self, Source, Unreadable};

/// The end of `reproit check --help`.
pub const FAILS: &str = "Check fails (exit code 1) when a verdict is `diverged`, or when a \
verdict is in `[check] block` in reproit.toml. The default list is `still_fails`, \
`different_failure`, and `changed`. `diverged` always fails, whatever the list says: replay \
met a call with no recording, so the result proves nothing. The output names the call and \
prints the `reproit keep <id> --answer <call_key> <file>` command that fills it in. A check \
that cannot run (seeded replay with no Docker or Podman and no [seeded] binaries) gets an \
error in place of a verdict. The other checks still run, and check exits with code 2. With no \
IDs and no kept checks, check exits with code 2: an empty check proves nothing.";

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
    pub seeded: bool,
    pub blocks: bool,
    pub answered: Vec<String>,
    pub stopped_at: Option<Stop>,
    /// The failure that `keep --expect-failure` pinned, as `status 503`.
    pub expected: Option<String>,
}

/// A check whose replay stopped with an error. It always blocks: an
/// unproven result never passes (decision 178).
#[derive(Clone, Debug, Serialize)]
pub struct CheckError {
    pub id: String,
    pub label: Label,
    pub route: String,
    pub error: String,
}

/// A verdict, the error that stopped one check (decision 186), or a check
/// that cannot be read (decision 302).
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Checked {
    Verdict(CheckResult),
    Error(CheckError),
    Unreadable(Unreadable),
}

/// Exit code 1 when a verdict blocks, and 2 when a check could not run.
pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let (captures, unreadable) = selected(&project, &args.ids)?;
    // The other checks run. Each one that cannot be read gets its line.
    let _ = bugs::name_unreadable(&unreadable);
    if captures.is_empty() {
        let _ = print(json, &unreadable, |_| {});
        return Ok(ExitCode::from(2));
    }
    let replay = args.replay.prepare(&project)?;
    // Text shows each result as soon as it is ready, JSON all at the end.
    let show: fn(&Checked) = if json { |_| {} } else { print_checked };
    let results = check_all(&replay, captures, unreadable, args.seeded, show);
    let count = |f: fn(&Checked) -> bool| results.iter().filter(|r| f(r)).count();
    let errors = count(|r| matches!(r, Checked::Error(_) | Checked::Unreadable(_)));
    let failed = count(|r| matches!(r, Checked::Verdict(v) if v.blocks));
    let _ = print(json, &results, |all| {
        let could_not = (errors > 0).then(|| format!(", {errors} could not run"));
        let could_not = could_not.unwrap_or_default();
        println!("{} checked, {failed} failed{could_not}", all.len());
    });
    let code = if errors > 0 { 2 } else { u8::from(failed > 0) };
    Ok(ExitCode::from(code))
}

pub fn check_all(
    replay: &Replay,
    captures: Vec<(Capture, Source)>,
    unreadable: Vec<Unreadable>,
    seeded: bool,
    show: fn(&Checked),
) -> Vec<Checked> {
    let unreadable = unreadable.into_iter().map(Checked::Unreadable);
    let checked = captures.into_iter().map(|(capture, source)| {
        match check_one(replay, &capture, &source, seeded) {
            Ok(result) => Checked::Verdict(result),
            Err(error) => Checked::Error(CheckError {
                id: capture.id.to_string(),
                label: capture.label,
                route: super::masked(&capture.target.name),
                error: error.masked().to_string(),
            }),
        }
    });
    checked.inspect(show).chain(unreadable).collect()
}

fn check_one(
    replay: &Replay,
    capture: &Capture,
    source: &Source,
    force_seeded: bool,
) -> Result<CheckResult, CliError> {
    let kept = matches!(source, Source::Kept(_));
    let decided = decide(replay, capture, force_seeded)?;
    let (end, comparison, seeded) = proof::proven(replay.project, capture, kept, decided)?;
    let command = answer::command("keep", capture.id.as_str(), replay.sandbox);
    Ok(CheckResult {
        id: capture.id.to_string(),
        label: capture.label,
        route: super::masked(&capture.target.name),
        blocks: blocks(replay.project, comparison.verdict, source),
        stopped_at: Stop::of(end.as_ref(), comparison.verdict, capture, &command),
        verdict: comparison.verdict,
        detail: super::masked(&comparison.detail),
        sandboxed: replay.sandbox,
        seeded,
        answered: answer::answered(capture),
        expected: compare::stated(capture),
    })
}

/// The end of the deciding replay, its comparison, and whether it was seeded.
pub type Decided = (Option<ReplayEnd>, Comparison, bool);

/// Strict replay, or seeded replay when a database or cache call changed,
/// for any strict verdict: a changed write in the prefix (a cache delete)
/// leaves the target reading state that the code no longer makes.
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
    // A forced seeded run also stops at a call that no seed part can run.
    let comparison = end.as_ref().and_then(unseedable).unwrap_or(comparison);
    Ok((end, comparison, true))
}

/// `unsupported` when strict replay stopped at a call of a system that has
/// no seed part: seeded replay cannot run that call live.
fn unseedable(end: &ReplayEnd) -> Option<Comparison> {
    let call = &end.unrecorded()?.call;
    let (system, ..) = call.statement().filter(|_| !call.runs_seeded())?;
    let detail = format!("a {system} call changed, and seeded replay cannot seed {system}");
    Some(Comparison::new(Verdict::Unsupported, detail))
}

/// `diverged` and `incomplete` always block: an unproven result must never
/// pass (decision 178). A check stale for too many commits blocks too.
fn blocks(project: &Project, verdict: Verdict, source: &Source) -> bool {
    let stale = |path| commits_since_change(&project.root, path).is_some_and(|c| c > STALE_COMMITS);
    matches!(verdict, Verdict::Diverged | Verdict::Incomplete)
        || project.config.check.block.contains(&verdict)
        || matches!(source, Source::Kept(path) if verdict == Verdict::Stale && stale(path))
}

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

/// The checks to run, and those that cannot be read.
pub type Selected = (Vec<(Capture, Source)>, Vec<Unreadable>);

pub fn selected(project: &Project, ids: &[String]) -> Result<Selected, CliError> {
    if ids.is_empty() {
        let (kept, unreadable) = sink::kept(project)?;
        if kept.is_empty() && unreadable.is_empty() {
            let reason = format!("no kept checks in {}", project.kept_dir().display());
            return Err(CliError::Usage(reason));
        }
        let check = |(path, capture)| (capture, Source::Kept(path));
        return Ok((kept.into_iter().map(check).collect(), unreadable));
    }
    let (mut captures, mut unreadable) = (Vec::new(), Vec::new());
    for id in ids {
        match sink::find(project, id)? {
            Ok(found) => captures.push(found),
            Err(error) => unreadable.push(error),
        }
    }
    Ok((captures, unreadable))
}

fn print_checked(checked: &Checked) {
    let (head, details): (String, Vec<String>) = match checked {
        Checked::Verdict(r) => {
            let pin = r.expected.as_deref();
            let verdict = answer::verdict_text(r.verdict, r.seeded, &r.answered, pin);
            let mark = if r.blocks { "FAIL" } else { "ok" };
            let sandbox = sandbox_label(r.sandboxed);
            let head = format!("{mark:<4} {verdict:<22} {:<34} {}{sandbox}", r.id, r.route);
            let stop = r.stopped_at.iter().flat_map(Stop::lines);
            let lines = r.detail.lines().map(str::to_owned).chain(stop);
            (head, lines.filter(|_| r.verdict != Verdict::Same).collect())
        }
        Checked::Error(e) => {
            let head = format!("FAIL {:<18} {:<34} {}", "error", e.id, e.route);
            (head, e.error.lines().map(str::to_owned).collect())
        }
        // `run` printed its line on stderr.
        Checked::Unreadable(_) => return,
    };
    println!("{head}");
    for line in details {
        println!("       {line}");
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
            unread: None,
            found: None,
        };
        let (reason, unrecorded) = ("changed".into(), Some(unrecorded));
        ReplayEnd::Diverged(Divergence { reason, unrecorded })
    }

    #[test]
    fn a_changed_call_of_a_system_with_no_seed_part_is_unsupported_seeded() {
        let found = unseedable(&stopped_at(System::Sqlite)).unwrap();
        assert_eq!(found.verdict, Verdict::Unsupported);
        assert!(
            found.detail.contains("cannot seed sqlite"),
            "{}",
            found.detail
        );
        assert_eq!(unseedable(&stopped_at(System::Postgres)), None);
        assert_eq!(unseedable(&stopped_at(System::Mysql)), None);
    }
}
