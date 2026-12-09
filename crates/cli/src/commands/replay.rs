//! `reproit <id>`: replays one capture and prints the verdict and the clues of what
//! separates it from the successes of its route. Replay is deterministic, so each rerun
//! reaches the same point. An error identity, or `--no-replay`, prints only the clues.

use crate::stdout::outln;
use std::process::ExitCode;

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::diff::{Diff, DiffError, diff_failure, diff_identity};
use reproit_record::config::shell_split;
use reproit_record::{Capture, CaptureId, Verdict};
use serde::Serialize;

use crate::answer::{self, Answer, Stop, Verb};
use crate::app::{self, Replay, ReplayFlags};
use crate::commands::check::{self, Decided};
use crate::commands::{port, print};
use crate::config::Project;
use crate::error::CliError;
use crate::proof;
use crate::sink::{self, Source};

/// What `reproit <id>` replays, and how.
#[derive(Debug, Default)]
pub struct Args {
    /// A capture or kept check ID, a unique ID prefix, or an error identity from `reproit bugs`.
    pub id: String,
    pub flags: Flags,
}

/// The flags of `reproit <id>`. The ID is a field of the top-level command, because
/// the replay has no command name (decision 344).
#[derive(clap::Args, Debug, Default)]
pub struct Flags {
    /// Answer the call where replay stopped: `--answer <call_key> <file>`. The file holds the
    /// result as a capture stores it, `{"ok": ...}` or `{"error": ...}`. Give one for each call.
    /// `reproit keep` takes the same flags to save the check.
    #[arg(long = "answer", num_args = 2, value_names = ["CALL_KEY", "FILE"])]
    pub answers: Vec<String>,
    /// Change one value of the capture before replay, as `keep --set` does:
    /// `<json pointer>=<json>`, for example `/target/effects/0/result={"ok":1}`.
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

impl Flags {
    /// The flags that were given, by name. A command refuses them, because they
    /// would else change nothing without a message.
    pub fn given(&self) -> Vec<&'static str> {
        let named = [
            ("--answer", !self.answers.is_empty()),
            ("--set", !self.set.is_empty()),
            ("--debugger", self.debugger),
            ("--rr", self.rr),
            ("--no-replay", self.no_replay),
            ("--no-sandbox", self.replay.no_sandbox),
            ("--no-build", self.replay.no_build),
        ];
        let given = named.into_iter().filter(|(_, given)| *given);
        given.map(|(name, _)| name).collect()
    }
}

#[derive(Debug, Serialize)]
pub struct ReplayReport {
    pub id: String,
    pub verdict: Verdict,
    pub detail: String,
    pub sandboxed: bool,
    pub seeded: bool,
    pub answered: Vec<String>,
    pub stopped_at: Option<Stop>,
    /// What separates the failure from the closest success of its route.
    pub diff: Option<Diff>,
    /// Why there is no diff, for example no stored success of the route.
    pub no_diff: Option<String>,
    /// The next step, before its `keep` command in `hint`.
    pub next: Option<String>,
    /// The `keep` command of the next step, with the flags of this run.
    pub hint: Option<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if args.flags.no_replay || is_identity(&args.id) {
        return Ok(print(json, &diff(&project, &args.id)?, print_diff));
    }
    let mut replay = args.flags.replay.prepare(&project)?;
    let report = replay_one(&mut replay, args)?;
    Ok(print(json, &report, |report| {
        let verdict = answer::verdict_text(report.verdict, report.seeded, &report.answered, None);
        let label = check::sandbox_label(report.sandboxed);
        outln!("{} {verdict}{label}: {}", report.id, report.detail);
        for line in report.stopped_at.iter().flat_map(Stop::lines) {
            outln!("  {line}");
        }
        if let (Some(next), Some(keep)) = (&report.next, &report.hint) {
            outln!("{next}: {keep}");
        }
        if args.flags.rr {
            outln!("debug the recording with `rr replay`");
        }
        match (&report.diff, &report.no_diff) {
            (Some(diff), _) => print_diff(diff),
            (None, Some(reason)) => outln!("no diff: {reason}"),
            (None, None) => {}
        }
    }))
}

pub fn replay_one(replay: &mut Replay, args: &Args) -> Result<ReplayReport, CliError> {
    let id = CaptureId::try_from(args.id.clone()).map_err(CliError::Usage)?;
    let (capture, source) = sink::load(replay.project, id.as_str())?;
    let mut capture = port::with_set(capture, &args.flags.set)?;
    let kept = matches!(source, Source::Kept(_)) && args.flags.set.is_empty();
    attach_debugger(replay, args)?;
    let mut answers = answer::read(&args.flags.answers, &capture)?;
    let decided = replay_answered(replay, &mut capture, &mut answers)?;
    answer::refuse_unused(&answers, &decided)?;
    let (end, comparison, seeded) = proof::proven(replay.project, &capture, kept, decided)?;
    let Comparison { verdict, detail } = comparison;
    let set = args.flags.set.iter().map(|value| ("--set", value));
    let command = answer::repeated(
        Verb::Replay,
        &args.id,
        &args.flags.replay,
        set.clone(),
        &args.flags.answers,
    );
    // A fix that ends in a deliberate error can pin it (decision 269).
    let pin = verdict == Verdict::DifferentFailure && proof::reproduced(replay.project, &capture)?;
    let keep = answer::repeated(
        Verb::Keep,
        &args.id,
        &args.flags.replay,
        set,
        &args.flags.answers,
    );
    let step = next_step(&capture, end.as_ref(), verdict, pin);
    // The same flags as this run, so the command replays the same way.
    let step = step.map(|(next, flag)| (next, format!("{keep} {flag}")));
    let (next, hint) = step.unzip();
    // A missing diff does not stop the replay.
    let stored = sink::stored(replay.project).map_err(|e| e.to_string());
    let clues = stored.and_then(|s| diff_failure(&capture, &s.0).map_err(|e| e.to_string()));
    let mut stopped_at = Stop::of(end.as_ref(), verdict, &capture, &command);
    if let (Some(stop), Some(end)) = (&mut stopped_at, &end) {
        stop.write_found(end, &replay.project.root, capture.id.as_str())?;
    }
    Ok(ReplayReport {
        id: capture.id.to_string(),
        verdict,
        detail: super::masked(&detail),
        sandboxed: replay.sandbox,
        seeded,
        answered: answer::answered(&capture),
        stopped_at,
        no_diff: clues.as_ref().err().cloned(),
        next,
        hint,
        diff: clues.ok(),
    })
}

/// The next step after a replay, and the `keep` flag for it: `--expect-failure` for a proven
/// `different_failure` (decision 269), or `--expect` for a crash at a call with no end (decision
/// 282) or a new status with the same error log (decision 305).
pub fn next_step(
    capture: &Capture,
    end: Option<&ReplayEnd>,
    verdict: Verdict,
    pin: bool,
) -> Option<(String, String)> {
    if pin {
        let next = "the code with the bug gave still_fails. To keep this failure";
        return Some((next.into(), "--expect-failure".into()));
    }
    if verdict != Verdict::StillFails {
        return None;
    }
    let cut = capture.replayability.cut().contains(&capture.target.id);
    if capture.pending_wait_ms().is_some() || cut {
        let next = "a fix bounds this wait (a timeout on the call or on the database server). Then \
             keep it";
        return Some((next.into(), "--expect <status>".into()));
    }
    let Some(ReplayEnd::Outcome { outcome, .. }) = end.map(ReplayEnd::target) else {
        return None;
    };
    let error = outcome.error.as_ref();
    let logged = error.is_some_and(|e| e.error_type == "error_log");
    let status = outcome.status;
    (logged && status != capture.target.outcome.status).then(|| {
        let next =
            format!("the status is now {status} and the error log stayed. If both are now correct");
        (next, format!("--expect {status}"))
    })
}

/// Sets up `--debugger` and `--rr`. Without them, replay runs as `check` runs it. A Node.js
/// app under `--inspect` needs a TCP port, so it runs unsandboxed.
fn attach_debugger(replay: &mut Replay, args: &Args) -> Result<(), CliError> {
    if !args.flags.debugger && !args.flags.rr {
        return Ok(());
    }
    let is_node = app::is_node(&replay.project.start_argv()?[0]);
    replay.sandbox &= !is_node;
    replay.interactive = true;
    if args.flags.rr {
        if !cfg!(target_os = "linux") {
            return Err(CliError::Usage("--rr needs Linux".into()));
        }
        // rr runs inside the sandbox, so the trace starts at the app itself.
        replay.launcher = vec!["rr".into(), "record".into()];
    } else if is_node {
        replay.program_args = vec!["--inspect=127.0.0.1:9229".into()];
    } else if let Ok(custom) = std::env::var("REPROIT_DEBUGGER") {
        replay.wrapper = shell_split(&custom).map_err(|e| CliError::Usage(e.to_string()))?;
    } else {
        // A debugger command takes the program and its arguments next.
        let wrapper = match std::env::consts::OS {
            "macos" => ["lldb", "--"],
            // -o: also debug the app, which the sandbox helper starts.
            "windows" => ["cdb", "-o"],
            _ => ["gdb", "--args"],
        };
        replay.wrapper = wrapper.map(str::to_owned).to_vec();
    }
    Ok(())
}

/// The diff of a failure capture, or of all failures of an error identity.
pub fn diff(project: &Project, target: &str) -> Result<Diff, CliError> {
    let usage = |error: DiffError| CliError::Usage(error.to_string());
    if is_identity(target) {
        let captures = sink::stored(project)?.0;
        return diff_identity(&target.to_ascii_lowercase(), &captures).map_err(usage);
    }
    let id = CaptureId::try_from(target.to_owned()).map_err(CliError::Usage)?;
    let (failure, _) = sink::load(project, id.as_str())?;
    diff_failure(&failure, &sink::stored(project)?.0).map_err(usage)
}

fn print_diff(diff: &Diff) {
    outln!("failures:  {}", diff.failures.join(", "));
    outln!("successes: {}", diff.successes.join(", "));
    for difference in &diff.differences {
        outln!("  {difference}");
    }
    match (diff.differences.len(), diff.omitted) {
        (0, _) => outln!("no field separates the failures from the successes"),
        (_, 0) => {}
        (_, omitted) => outln!("  {omitted} more differences are not shown"),
    }
}

/// An error identity is `ErrorIdentity::key()`: 16 hex characters.
pub fn is_identity(text: &str) -> bool {
    text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Replays as `check` does, and again after each answer to the stop. Each is used once.
pub fn replay_answered(
    replay: &Replay,
    capture: &mut Capture,
    answers: &mut [Answer],
) -> Result<Decided, CliError> {
    loop {
        let decided = check::decide(replay, capture, false)?;
        let (end, comparison, _) = &decided;
        let stops = matches!(comparison.verdict, Verdict::Diverged | Verdict::Incomplete);
        let stop = end.as_ref().and_then(ReplayEnd::deciding);
        match stop.filter(|_| stops).cloned() {
            Some(stop) if answer::fill(capture, &stop, answers)? => {}
            _ => return Ok(decided),
        }
    }
}
