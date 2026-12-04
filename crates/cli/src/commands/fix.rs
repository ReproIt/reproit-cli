//! `reproit fix`: replays one capture, prints the verdict, and prints the
//! clues of what separates it from the successes of its route. Run it again
//! after each edit. Replay is deterministic, so every rerun reaches the
//! same point.
//!
//! - When replay stops at a call with no recording, fix names the call and
//!   prints the `--answer <call_key> <file>` flag that fills it in.
//! - `--set effect.<seq>.result=<json>` changes one recorded effect of the
//!   target. `<operation>.effect.<seq>.result=<json>` changes one of another
//!   operation.
//! - `--debugger` starts the app under `lldb` (macOS), `gdb` (Linux), or
//!   `cdb` (Windows), or `REPROIT_DEBUGGER`. A Node.js app runs with `node
//!   --inspect`, which needs a TCP port, so it runs without the network
//!   sandbox and the result is labeled `unsandboxed`.
//! - `--rr` records the replay with rr (Linux). Debug it later with
//!   `rr replay`.
//! - An error identity (16 hex characters), or `--no-replay`, prints only
//!   the clues. They come from stored captures, with no replay.

use std::process::ExitCode;

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::diff::{Diff, DiffError, diff_failure, diff_identity};
use reproit_record::config::shell_split;
use reproit_record::{Capture, CaptureId, OperationId, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::answer::{self, Answer, Stop};
use crate::app::{self, Override, Replay, ReplayFlags};
use crate::commands::check::{self, Decided};
use crate::commands::print;
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, Default)]
pub struct Args {
    /// A capture or kept check ID, a unique ID prefix, or an error identity
    /// from `reproit bugs`.
    pub id: String,
    /// Answer the call where replay stopped: `--answer <call_key> <file>`.
    /// The file holds the result as a capture stores it, `{"ok": ...}` or
    /// `{"error": ...}`. Give one for each call. `reproit keep` takes the
    /// same flags to save the check.
    #[arg(long = "answer", num_args = 2, value_names = ["CALL_KEY", "FILE"])]
    pub answers: Vec<String>,
    /// Change one recorded effect: `effect.<seq>.result=<json>`.
    #[arg(long = "set")]
    pub set: Vec<String>,
    /// Start the app under a debugger, or `node --inspect` for Node.js.
    #[arg(long)]
    pub debugger: bool,
    /// Record the replay with rr (Linux only).
    #[arg(long)]
    pub rr: bool,
    /// Print only the clues from stored captures, with no replay.
    #[arg(long)]
    pub no_replay: bool,
    #[command(flatten)]
    pub replay: ReplayFlags,
}

#[derive(Debug, Serialize)]
pub struct FixReport {
    pub id: String,
    pub verdict: Verdict,
    pub detail: String,
    pub sandboxed: bool,
    /// The verdict comes from seeded replay against a real database.
    pub seeded: bool,
    /// The calls that `--answer` filled in.
    pub answered: Vec<String>,
    /// The call where replay stopped, when it had no recording.
    pub stopped_at: Option<Stop>,
    /// What separates the failure from the closest success of its route.
    pub diff: Option<Diff>,
    /// Why there is no diff, for example no stored success of the route.
    pub no_diff: Option<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if args.no_replay || is_identity(&args.id) {
        return Ok(print(json, &diff(&project, &args.id)?, print_diff));
    }
    let mut replay = args.replay.prepare(&project)?;
    let report = fix_one(&mut replay, args)?;
    Ok(print(json, &report, |report| {
        let verdict = answer::verdict_text(report.verdict, report.seeded, &report.answered);
        let label = check::sandbox_label(report.sandboxed);
        println!("{} {verdict}{label}: {}", report.id, report.detail);
        for line in report.stopped_at.iter().flat_map(Stop::lines) {
            println!("  {line}");
        }
        if args.rr {
            println!("debug the recording with `rr replay`");
        }
        match (&report.diff, &report.no_diff) {
            (Some(diff), _) => print_diff(diff),
            (None, Some(reason)) => println!("no diff: {reason}"),
            (None, None) => {}
        }
    }))
}

pub fn fix_one(replay: &mut Replay, args: &Args) -> Result<FixReport, CliError> {
    let id = CaptureId::try_from(args.id.clone()).map_err(CliError::Usage)?;
    let (mut capture, _) = sink::load(replay.project, id.as_str())?;
    replay.overrides = parse_overrides(&args.set, &capture.target.id)?;
    attach_debugger(replay, args)?;
    let mut answers = answer::read(&args.answers, &capture)?;
    let (end, Comparison { verdict, detail }, seeded) =
        replay_answered(replay, &mut capture, &mut answers)?;
    answer::refuse_unused(&answers)?;
    let set = args.set.iter().map(|value| ("--set", value));
    let command = answer::repeated("fix", &args.id, &args.replay, set, &args.answers);
    let clues = clues(replay.project, &capture);
    Ok(FixReport {
        id: capture.id.to_string(),
        verdict,
        detail,
        sandboxed: replay.sandbox,
        seeded,
        answered: answer::answered(&capture),
        stopped_at: Stop::of(end.as_ref(), verdict, &capture, &command),
        no_diff: clues.as_ref().err().cloned(),
        diff: clues.ok(),
    })
}

/// Sets up `--debugger` and `--rr`. Without them, replay runs as `check`
/// runs it: the app log goes to a file, and every step has a time limit.
fn attach_debugger(replay: &mut Replay, args: &Args) -> Result<(), CliError> {
    if !args.debugger && !args.rr {
        return Ok(());
    }
    let is_node = app::is_node(&replay.project.start_argv()?[0]);
    replay.sandbox &= !is_node;
    replay.interactive = true;
    if args.rr {
        if !cfg!(target_os = "linux") {
            return Err(CliError::Usage("--rr needs Linux".into()));
        }
        // rr runs inside the sandbox, so the trace starts at the app itself.
        replay.launcher = vec!["rr".into(), "record".into()];
    } else if is_node {
        replay.program_args = vec!["--inspect=127.0.0.1:9229".into()];
    } else {
        replay.wrapper = debugger()?;
    }
    Ok(())
}

/// The clues of a capture: its diff with the closest success of its route,
/// or why there is none. A missing diff does not stop fix.
fn clues(project: &Project, capture: &Capture) -> Result<Diff, String> {
    let stored = sink::stored(project).map_err(|e| e.to_string())?;
    diff_failure(capture, &stored).map_err(|e| e.to_string())
}

/// The diff of a failure capture, or of all failures of an error identity.
pub fn diff(project: &Project, target: &str) -> Result<Diff, CliError> {
    let usage = |error: DiffError| CliError::Usage(error.to_string());
    if is_identity(target) {
        let captures = sink::stored(project)?;
        return diff_identity(&target.to_ascii_lowercase(), &captures).map_err(usage);
    }
    let id = CaptureId::try_from(target.to_owned()).map_err(CliError::Usage)?;
    let (failure, _) = sink::load(project, id.as_str())?;
    diff_failure(&failure, &sink::stored(project)?).map_err(usage)
}

fn print_diff(diff: &Diff) {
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
}

/// An error identity is `ErrorIdentity::key()`: 16 hex characters.
pub fn is_identity(text: &str) -> bool {
    text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Replays as `check` does. While replay stops at a call that an answer
/// fills, adds the answer and replays again. Each answer is used once, so
/// this replays at most once more than there are answers.
pub fn replay_answered(
    replay: &Replay,
    capture: &mut Capture,
    answers: &mut [Answer],
) -> Result<Decided, CliError> {
    let mut decided = check::decide(replay, capture, false)?;
    loop {
        let (end, comparison, _) = &decided;
        let stop = end.as_ref().and_then(ReplayEnd::unrecorded).cloned();
        let stopped = matches!(comparison.verdict, Verdict::Diverged | Verdict::Incomplete);
        match stop.filter(|_| stopped) {
            Some(stop) if answer::fill(capture, &stop, answers)? => {
                decided = check::decide(replay, capture, false)?;
            }
            _ => return Ok(decided),
        }
    }
}

/// The debugger command that takes the program and its arguments next.
fn debugger() -> Result<Vec<String>, CliError> {
    if let Ok(custom) = std::env::var("REPROIT_DEBUGGER") {
        return shell_split(&custom).map_err(|e| CliError::Usage(e.to_string()));
    }
    let wrapper = match std::env::consts::OS {
        "macos" => ["lldb", "--"],
        // -o: also debug the app, which the sandbox helper starts.
        "windows" => ["cdb", "-o"],
        _ => ["gdb", "--args"],
    };
    Ok(wrapper.map(str::to_owned).to_vec())
}

/// Each `effect.<seq>.result=<json>`, or `<operation>.effect.<seq>.result=<json>`.
pub fn parse_overrides(set: &[String], target: &OperationId) -> Result<Vec<Override>, CliError> {
    const FORM: &str = "effect.<seq>.result=<json>";
    let parse = |text: &String| {
        let (path, result) = split_set(text, FORM)?;
        let (operation, rest) = match path.rsplit_once(".effect.") {
            Some((operation, rest)) => (OperationId::try_from(operation.to_owned()), Some(rest)),
            None => (Ok(target.clone()), path.strip_prefix("effect.")),
        };
        let operation = operation.map_err(CliError::Usage)?;
        let seq = rest.and_then(|rest| rest.strip_suffix(".result")?.parse::<u32>().ok());
        let seq = seq.ok_or_else(|| set_error(text, &format!("expected {FORM}")))?;
        Ok((operation, seq, result))
    };
    set.iter().map(parse).collect()
}

fn set_error(text: &str, why: &str) -> CliError {
    CliError::Usage(format!("--set {text:?}: {why}"))
}

/// Splits a `--set` value at `=` and reads the JSON after it. `form` is the
/// expected shape, for the error. `fix` and the port of `keep` share it.
pub fn split_set<'a>(text: &'a str, form: &str) -> Result<(&'a str, Value), CliError> {
    let shape = || set_error(text, &format!("expected {form}"));
    let (path, json) = text.split_once('=').ok_or_else(shape)?;
    let value = serde_json::from_str(json);
    let value = value.map_err(|e| set_error(text, &format!("the value is not JSON: {e}")))?;
    Ok((path, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse() {
        let target = OperationId::try_from("h3".to_owned()).unwrap();
        let parse = |texts: &[&str]| {
            let set: Vec<String> = texts.iter().map(|text| (*text).to_owned()).collect();
            parse_overrides(&set, &target)
        };
        let parsed = parse(&["effect.12.result={\"ok\":1}", "h1.effect.0.result=null"]).unwrap();
        assert_eq!((parsed[0].0.as_str(), parsed[0].1), ("h3", 12));
        assert_eq!((parsed[1].0.as_str(), parsed[1].1), ("h1", 0));
        assert!(parse(&["effect.x.result=1"]).is_err());
        assert!(parse(&["effect.1.result=not json"]).is_err());
        // One bad value fails the whole list.
        assert!(parse(&["effect.1.result=1", "effect.2"]).is_err());
        assert_eq!(parse(&[]).unwrap(), Vec::<Override>::new());
    }
}
