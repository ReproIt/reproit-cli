//! Builds the user app and replays one capture: the app starts in the sandbox,
//! the engine serves its startup effects, then the CLI runs the prefix and the
//! target over the control channel.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind::{TimedOut, WouldBlock};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::{Comparison, ReplayEnd, compare};
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::{
    ControlChannel, Divergence, ENV_MODE, ENV_SOCKET, ENV_TOKEN, Ran, ReplayServer, ServeError,
};
use reproit_record::OperationKind::{Cron, Http, Job};
use reproit_record::{Capture, Operation, OperationId};

use crate::config::Project;
use crate::crash;
use crate::error::CliError;
use crate::proof;
use crate::sandbox;
use crate::seeded::Run;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// Time for the replayed app to reach a pending call, after its recorded wait.
pub const PENDING_GRACE: Duration = Duration::from_secs(1);
const LOG_TAIL_LINES: usize = 20;
/// The environment a process needs to start and find its tools, no secrets.
const KEPT_ENV: &str = "PATH HOME USER LANG TMPDIR TEMP TMP SystemRoot SystemDrive USERPROFILE \
                        APPDATA LOCALAPPDATA PATHEXT COMSPEC WINDIR NODE_OPTIONS";

#[derive(clap::Args, Debug, Default)]
pub struct ReplayFlags {
    /// Run without the network sandbox. Results are labeled `unsandboxed`.
    #[arg(long)]
    pub no_sandbox: bool,
    /// Skip `[app] build`.
    #[arg(long)]
    pub no_build: bool,
}

impl ReplayFlags {
    pub fn prepare<'a>(&self, project: &'a Project) -> Result<Replay<'a>, CliError> {
        if let Some(build) = project.config.app.build.as_ref().filter(|_| !self.no_build) {
            let ran = shell(project, build).stdout(Stdio::null()).status();
            let status = ran.map_err(|e| CliError::Build(format!("cannot run {build:?}: {e}")))?;
            if !status.success() {
                return Err(CliError::Build(format!("{build:?} exited with {status}")));
            }
        }
        Ok(Replay {
            project,
            sandbox: !self.no_sandbox,
            wrapper: Vec::new(),
            launcher: Vec::new(),
            program_args: Vec::new(),
            interactive: false,
        })
    }
}

/// A shell command from `reproit.toml`, run in the project root.
pub fn shell(project: &Project, command: &str) -> Command {
    let flag = if cfg!(windows) { "/C" } else { "-c" };
    let mut shell = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    shell.args([flag, command]).current_dir(&project.root);
    shell
}

/// Whether the program is Node.js. Windows names are not case sensitive.
pub fn is_node(program: &str) -> bool {
    let stem = Path::new(program).file_stem();
    stem.is_some_and(|stem| stem.eq_ignore_ascii_case("node"))
}

pub struct Replay<'a> {
    pub project: &'a Project,
    pub sandbox: bool,
    /// The debugger command that starts the sandboxed app, for `reproit fix --debugger`.
    pub wrapper: Vec<String>,
    /// A command inside the sandbox that starts the app: `rr record`.
    pub launcher: Vec<String>,
    /// Extra arguments that go right after the program, for `node --inspect`.
    pub program_args: Vec<String>,
    /// Debugging: the app shares the terminal and nothing times out.
    pub interactive: bool,
}

impl Replay<'_> {
    /// A replay, its comparison, and whether a database or cache call had no
    /// recording, which seeded replay can still check.
    pub fn run(
        &self,
        capture: &Capture,
        mut seeding: Option<&mut Run>,
    ) -> Result<(ReplayEnd, Comparison, bool), CliError> {
        let dir = tempfile::Builder::new().prefix("reproit-").tempdir();
        let dir = dir.map_err(|e| CliError::io("temporary directory", &e))?;
        let token = random_token();
        let mut matcher = Matcher::new(capture);
        matcher.seeded = seeding.is_some();
        let server = ReplayServer::bind(&dir.path().join("r.sock"), token.clone(), matcher)
            .map_err(|e| CliError::Replay(e.to_string()))?;
        let seeded_env = match &mut seeding {
            Some(seeding) => seeding.prepare(dir.path()).map_err(CliError::Replay)?,
            None => Vec::new(),
        };
        let mut child = self.start(dir.path(), &token, &seeded_env)?;
        let log = &dir.path().join("app.log");
        let day = Duration::from_hours(24);
        let limit = |normal: Duration| if self.interactive { day } else { normal };
        let end = match accept(&server, &mut child, limit(STARTUP_TIMEOUT)) {
            Err(reason) => crashed(&server, 0, &reason, log),
            Ok(mut control) => {
                let limit = limit(OPERATION_TIMEOUT);
                let end = match &mut seeding {
                    None => drive_strict(&server, capture, &mut control, &mut child, log, limit),
                    Some(seeding) => drive_seeded(&server, capture, &mut control, log, seeding),
                };
                control.shutdown();
                end
            }
        };
        if wait_up_to(&mut child, EXIT_GRACE).is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(seeding) = &mut seeding {
            seeding.finish(server.seeded_calls());
        }
        let mut comparison = compare(capture, &end, &self.project.config.compare.ignore);
        if let new @ 1.. = server.startup_new() {
            let note = format!("\nnew startup clock or random reads: {new}");
            comparison.detail.push_str(&note);
        }
        // Each seeded run is read on its own, as each must pass.
        let seeded = seeding.is_some();
        let comparison = proof::after_prefix(self.project, capture, &end, seeded, comparison)?;
        Ok((end, comparison, server.diverged_at_state()))
    }

    fn start(&self, dir: &Path, token: &str, seeded: &[(&str, String)]) -> Result<Child, CliError> {
        let mut argv = self.project.start_argv()?;
        argv.splice(1..1, self.program_args.iter().cloned());
        argv.splice(0..0, self.launcher.iter().cloned());
        let sandboxed = sandbox::command(&argv, dir, &self.project.root, self.sandbox)?;
        // The debugger runs outside the sandbox and starts the sandboxed app.
        let mut wrapped: Vec<&OsStr> = self.wrapper.iter().map(OsStr::new).collect();
        wrapped.push(sandboxed.get_program());
        wrapped.extend(sandboxed.get_args());
        let mut command = Command::new(wrapped[0]);
        command.args(&wrapped[1..]).current_dir(&self.project.root);
        // The app sees only what it needs to start. A hooked read returns the
        // recorded mask, and an unhooked read finds no real secret.
        let kept_env = KEPT_ENV.split_whitespace();
        let kept_env = kept_env.filter_map(|name| Some((name, std::env::var_os(name)?)));
        command.env_clear().envs(kept_env).env(ENV_MODE, "replay");
        command.env(ENV_SOCKET, dir.join("r.sock"));
        command.envs(seeded.iter().map(|(name, value)| (*name, value)));
        command.env(ENV_TOKEN, token).env_remove("REPROIT_FAULT");
        if !self.interactive {
            let file =
                File::create(dir.join("app.log")).map_err(|e| CliError::io("app log", &e))?;
            let copy = file.try_clone().map_err(|e| CliError::io("app log", &e))?;
            command.stdin(Stdio::null()).stdout(file).stderr(copy);
        }
        let spawned = command.spawn();
        spawned.map_err(|e| CliError::Replay(format!("cannot start {:?}: {e}", argv.join(" "))))
    }
}

fn drive_strict(
    server: &ReplayServer,
    capture: &Capture,
    control: &mut ControlChannel,
    child: &mut Child,
    log: &Path,
    limit: Duration,
) -> ReplayEnd {
    // A prefix operation that diverges ends with the error its call got, and
    // replay goes on, so a change in an earlier route does not hide the
    // target. `compare` then keeps only the verdicts that this cannot fake.
    let mut prefix_divergence = Vec::new();
    for operation in driven(capture) {
        let before = server.divergence_count();
        let named = format!("{} ({})", operation.id, operation.name);
        if let Err(error) = control.run(operation, limit) {
            let reason = format!("prefix operation {named}: {error}");
            return crashed(server, before, &reason, log);
        }
        // The reason names its operation (see `Matcher::answer`).
        if let Some(divergence) = server.divergence_since(before) {
            prefix_divergence.push(divergence);
        }
    }
    let before = server.divergence_count();
    let pending = pending_wait(capture);
    let end = match control.run(&capture.target, pending.map_or(limit, |p| p.min(limit))) {
        Ok(ran) => outcome(ran),
        Err(_)
            if let Some(end) = still_waits(capture)
                && matches!(child.try_wait(), Ok(None)) =>
        {
            end
        }
        Err(error) => {
            let reason = format!("target {}: {error}", capture.target.id);
            let status = wait_up_to(child, EXIT_GRACE);
            let kind = status.and_then(crash::kind_of);
            let detail = with_log(&reason, log);
            match kind.filter(|_| server.divergence_since(before).is_none()) {
                Some(kind) => ReplayEnd::Exited { kind, detail },
                None => crashed(server, before, &reason, log),
            }
        }
    };
    let diverged = server.divergence_since(before).map(ReplayEnd::Diverged);
    let end = Box::new(recording_end(server, capture).or(diverged).unwrap_or(end));
    if prefix_divergence.is_empty() {
        return *end;
    }
    let prefix = prefix_divergence;
    ReplayEnd::AfterPrefixDivergence { prefix, end }
}

/// A call pending at the crash never answers. Replay waits the recorded time
/// to the crash, and a little for the app to reach the call (decision 240).
fn pending_wait(capture: &Capture) -> Option<Duration> {
    (capture.pending_wait_ms()).map(|ms| Duration::from_millis(ms) + PENDING_GRACE)
}

/// After the wait, an app that still waits ends as the recorded crash.
fn still_waits(capture: &Capture) -> Option<ReplayEnd> {
    let (wait, crash) = (pending_wait(capture)?, capture.crash.as_ref()?);
    let detail = format!("after {wait:?} the app still waited for the call that was pending");
    let kind = crash.kind.clone();
    Some(ReplayEnd::Exited { kind, detail })
}

/// Replay of a crash target went past the end of its recording, where the
/// crash came (decision 266).
fn recording_end(server: &ReplayServer, capture: &Capture) -> Option<ReplayEnd> {
    let (at, kind) = (
        server.recording_end()?,
        capture.crash.as_ref()?.kind.clone(),
    );
    let detail = format!("the recording of the target ends before {at}, where the crash came");
    Some(ReplayEnd::Exited { kind, detail })
}

/// Seeded replay: seeds after the startup, then runs the prefix and the
/// target, with operations that overlapped in the recording at the same
/// time, in recorded start order. Any call without a recording diverges.
fn drive_seeded(
    server: &ReplayServer,
    capture: &Capture,
    control: &mut ControlChannel,
    log: &Path,
    seeding: &mut Run,
) -> ReplayEnd {
    if let Err(reason) = seeding.seed() {
        return ReplayEnd::Crashed(format!("seeding the database failed: {reason}"));
    }
    let mut operations: Vec<&Operation> = driven(capture).chain([&capture.target]).collect();
    operations.sort_by_key(|operation| operation.span.map(|span| span.start_us));
    server.keep_order(seeding.order.clone());
    let mut running: Vec<&Operation> = Vec::new();
    let (mut target, mut result) = (None, Ok(()));
    let mut waits_until = None;
    // Before the next operation starts, the running ones that do not overlap
    // it end. After the last, all of them end.
    for next in operations.into_iter().map(Some).chain([None]) {
        let overlaps = |op: &&Operation| {
            let spans = next.and_then(|next| op.span.zip(next.span));
            spans.is_some_and(|(a, b)| a.overlaps(b))
        };
        while result.is_ok() && !running.is_empty() && !running.iter().any(overlaps) {
            let left = waits_until.map(|at: Instant| at.saturating_duration_since(Instant::now()));
            let timeout = left.map_or(OPERATION_TIMEOUT, |left| left.min(OPERATION_TIMEOUT));
            result = control.next_outcome(timeout).map(|(id, ran)| {
                server.finished(&id);
                running.retain(|op| op.id != id);
                if id == capture.target.id {
                    target = Some(outcome(ran));
                }
            });
        }
        if let Some(next) = next {
            if next.id == capture.target.id {
                seeding.hold(capture);
                waits_until = pending_wait(capture).map(|wait| Instant::now() + wait);
            }
            result = result.and_then(|()| control.start(next));
            running.push(next);
        }
    }
    let timed_out = |e: &ServeError| matches!(e, ServeError::Io(e) if matches!(e.kind(), WouldBlock | TimedOut));
    if let (Err(error), None, Some(end)) = (&result, &target, still_waits(capture))
        && (waits_until.is_some() && timed_out(error))
    {
        return end;
    }
    if let Some(end) = recording_end(server, capture) {
        return seeded_end(server, capture, end);
    }
    // A call without a recording decides first, also over an outcome.
    match (result, target) {
        (Ok(()), Some(end)) => seeded_end(server, capture, end),
        (Err(error), _) => crashed(server, 0, &format!("seeded replay: {error}"), log),
        (Ok(()), None) => crashed(server, 0, "seeded replay: the target gave no outcome", log),
    }
}

/// A divergence in the target decides. Divergences only in prefix operations
/// end those operations, as in strict replay (decisions 89 and 254).
fn seeded_end(server: &ReplayServer, capture: &Capture, end: ReplayEnd) -> ReplayEnd {
    let Some(first) = server.divergence_since(0) else {
        return end;
    };
    let in_prefix = |id: &OperationId| capture.prefix.iter().any(|op| &op.id == id);
    let ended = |divergence: &Divergence| {
        let operation = divergence.unrecorded.as_ref()?.operation.clone();
        in_prefix(top_operation(capture, &operation)).then_some(operation)
    };
    let Some(all) = server.divergences() else {
        return ReplayEnd::Diverged(first);
    };
    let (mut seen, mut prefix, mut end) = (HashSet::new(), Vec::new(), end);
    for divergence in all {
        // The target's own call decides, as in strict replay (decision 264).
        let Some(operation) = ended(&divergence) else {
            end = ReplayEnd::Diverged(divergence);
            break;
        };
        if seen.insert(operation) {
            prefix.push(divergence);
        }
    }
    if prefix.is_empty() {
        return end;
    }
    let end = Box::new(end);
    ReplayEnd::AfterPrefixDivergence { prefix, end }
}

fn outcome(ran: Ran) -> ReplayEnd {
    ReplayEnd::Outcome {
        outcome: ran.outcome,
        handled: ran.handled,
        peak_memory_bytes: ran.peak_memory_bytes,
    }
}

/// The operation that runs `id`: a child task runs inside its parent.
pub fn top_operation<'a>(capture: &'a Capture, id: &'a OperationId) -> &'a OperationId {
    let child = capture.children.iter().find(|op| &op.id == id);
    child.and_then(|op| op.parent.as_ref()).unwrap_or(id)
}

/// The prefix operations the CLI runs. A task runs inside its parent.
pub fn driven(capture: &Capture) -> impl Iterator<Item = &Operation> {
    let prefix = capture.prefix.iter();
    prefix.filter(|op| matches!(op.kind(), Http | Job | Cron))
}

fn accept(
    server: &ReplayServer,
    child: &mut Child,
    limit: Duration,
) -> Result<ControlChannel, String> {
    let started = Instant::now();
    loop {
        match server.accept_control(Duration::from_millis(200)) {
            Ok(control) => return Ok(control),
            Err(ServeError::NoConnection(_)) => {}
            Err(error) => return Err(error.to_string()),
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("the app exited during startup with {status}"));
        }
        if server.divergence_since(0).is_some() {
            return Err("startup diverged".into());
        }
        if started.elapsed() > limit {
            return Err(format!("the app did not finish startup within {limit:?}"));
        }
    }
}

/// The end of a replay that stopped. A call without a recording since the
/// `since`-th one is the cause, else the app log tells.
fn crashed(server: &ReplayServer, since: usize, reason: &str, log: &Path) -> ReplayEnd {
    let crashed = || ReplayEnd::Crashed(with_log(reason, log));
    let diverged = server.divergence_since(since);
    diverged.map_or_else(crashed, ReplayEnd::Diverged)
}

fn with_log(reason: &str, log: &Path) -> String {
    let text = std::fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n");
    if tail.is_empty() {
        return reason.to_owned();
    }
    format!("{reason}\n--- app log (last lines) ---\n{tail}")
}

pub(crate) fn wait_up_to(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

pub fn random_token() -> String {
    let mut bytes = [0_u8; 16];
    // Without OS randomness the token is predictable, but the socket lives in
    // a private temporary directory, so only this user can reach it.
    let _ = fill_random(&mut bytes);
    hex::encode(bytes)
}

pub fn fill_random(dest: &mut [u8]) -> Result<(), CliError> {
    getrandom::fill(dest).map_err(|e| CliError::Io("OS random source".into(), e.to_string()))
}
