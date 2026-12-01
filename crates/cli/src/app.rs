//! Builds the user app and replays one capture against it.
//!
//! Replay starts the app with `REPROIT_MODE=replay` inside the sandbox. The
//! engine serves the startup effects while the app boots. Then the CLI runs
//! the prefix operations, then the target, over the control channel, and
//! reads the target's outcome.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::ReplayEnd;
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::{
    ControlChannel, ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayServer, SeededCalls, ServeError,
};
use reproit_record::{Capture, Operation, OperationId, OperationKind, Span};
use serde_json::Value;

use crate::config::Project;
use crate::crash;
use crate::error::CliError;
use crate::sandbox;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(5);
const LOG_TAIL_LINES: usize = 20;
/// Environment variables a replayed app keeps: the ones a process needs to
/// start and to find its tools, none that hold secrets.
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
    pub fn prepare(&self, project: &Project) -> Result<ReplayOptions, CliError> {
        if !self.no_build {
            build(project)?;
        }
        Ok(ReplayOptions {
            sandbox: !self.no_sandbox,
            ..ReplayOptions::default()
        })
    }
}

pub fn build(project: &Project) -> Result<(), CliError> {
    let Some(build) = &project.config.app.build else {
        return Ok(());
    };
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let status = Command::new(shell)
        .args([flag, build])
        .current_dir(&project.root)
        .stdout(Stdio::null())
        .status()
        .map_err(|e| CliError::Build(format!("cannot run {build:?}: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::Build(format!("{build:?} exited with {status}")))
    }
}

/// Whether the program is Node.js. Windows names are not case sensitive.
pub fn is_node(program: &str) -> bool {
    Path::new(program)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("node"))
}

/// One perturbation: `effect.<seq>.result=<json>` on an operation.
#[derive(Clone, Debug)]
pub struct Override {
    pub operation: OperationId,
    pub seq: u32,
    pub result: Value,
}

#[derive(Clone, Debug, Default)]
pub struct ReplayOptions {
    pub sandbox: bool,
    /// The debugger command that starts the sandboxed app, for `reproit debug`.
    pub wrapper: Vec<String>,
    /// A command inside the sandbox that starts the app: `rr record`.
    pub launcher: Vec<String>,
    /// Extra arguments that go right after the program, for `node --inspect`.
    pub program_args: Vec<String>,
    pub overrides: Vec<Override>,
    /// Debugging: the app shares the terminal and nothing times out.
    pub interactive: bool,
}

/// Seeded replay (decisions 94 and 95): what a replay needs besides the
/// recording.
pub trait Seeding {
    /// Starts the relays to the servers in the replay directory, and gives
    /// the app's seeded environment.
    fn prepare(&self, dir: &Path) -> Result<Vec<(&'static str, String)>, String>;
    /// Writes the recorded state, after the app's startup made the schema.
    fn seed(&self) -> Result<(), String>;
    /// Takes the live calls of the replay when it ends.
    fn finish(&self, calls: SeededCalls);
}

pub fn replay(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
) -> Result<ReplayEnd, CliError> {
    Ok(replay_with(project, capture, options, None)?.0)
}

/// A replay, and whether a database or cache call had no recording, which
/// seeded replay can still check. With `seeding`, the replay is seeded.
pub fn replay_with(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
    seeding: Option<&dyn Seeding>,
) -> Result<(ReplayEnd, bool), CliError> {
    let dir = tempfile::Builder::new()
        .prefix("reproit-")
        .tempdir()
        .map_err(|e| CliError::io("temporary directory", &e))?;
    let socket = dir.path().join("r.sock");
    let token = random_token();
    let mut matcher = Matcher::new(capture);
    matcher.seeded = seeding.is_some();
    for item in &options.overrides {
        matcher
            .set_result(&item.operation, item.seq, item.result.clone())
            .map_err(CliError::Usage)?;
    }
    let server = ReplayServer::bind(&socket, token.clone(), matcher)
        .map_err(|e| CliError::Replay(e.to_string()))?;
    let log_path = dir.path().join("app.log");
    let seeded_env = match seeding {
        Some(seeding) => seeding.prepare(dir.path()).map_err(CliError::Replay)?,
        None => Vec::new(),
    };
    let paths = Paths {
        dir: dir.path(),
        socket: &socket,
        log: &log_path,
    };
    let mut child = start(project, options, &paths, &token, &seeded_env)?;
    let end = match seeding {
        None => drive(&server, capture, options, &mut child, &log_path),
        Some(seeding) => drive_seeded(&server, capture, &mut child, &log_path, seeding),
    };
    if wait_up_to(&mut child, EXIT_GRACE).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(seeding) = seeding {
        seeding.finish(server.seeded_calls());
    }
    Ok((end, server.diverged_at_state()))
}

struct Paths<'a> {
    dir: &'a Path,
    socket: &'a Path,
    log: &'a Path,
}

fn start(
    project: &Project,
    options: &ReplayOptions,
    paths: &Paths,
    token: &str,
    seeded_env: &[(&str, String)],
) -> Result<Child, CliError> {
    let Paths { dir, socket, log } = *paths;
    let mut argv = project.start_argv()?;
    argv.splice(1..1, options.program_args.iter().cloned());
    argv.splice(0..0, options.launcher.iter().cloned());
    let sandboxed = sandbox::command(&argv, dir, &project.root, options.sandbox)?;
    // The debugger runs outside the sandbox and starts the sandboxed app.
    let mut command = match options.wrapper.split_first() {
        None => sandboxed,
        Some((debugger, debugger_args)) => {
            let mut wrapped = Command::new(debugger);
            wrapped.args(debugger_args).arg(sandboxed.get_program());
            wrapped.args(sandboxed.get_args());
            wrapped
        }
    };
    // The app sees only what it needs to start. A hooked read returns the
    // recorded mask, and an unhooked read finds no real secret.
    let kept_env = KEPT_ENV.split_whitespace();
    let kept_env = kept_env.filter_map(|name| Some((name, std::env::var_os(name)?)));
    command
        .env_clear()
        .envs(kept_env)
        .current_dir(&project.root)
        .env(ENV_MODE, "replay")
        .env(ENV_SOCKET, socket)
        .env(ENV_TOKEN, token)
        .envs(seeded_env.iter().map(|(name, value)| (*name, value)))
        .env_remove("REPROIT_FAULT");
    if !options.interactive {
        let file = File::create(log).map_err(|e| CliError::io("app log", &e))?;
        let copy = file.try_clone().map_err(|e| CliError::io("app log", &e))?;
        command.stdin(Stdio::null()).stdout(file).stderr(copy);
    }
    command
        .spawn()
        .map_err(|e| CliError::Replay(format!("cannot start {:?}: {e}", argv.join(" "))))
}

fn drive(
    server: &ReplayServer,
    capture: &Capture,
    options: &ReplayOptions,
    child: &mut Child,
    log: &Path,
) -> ReplayEnd {
    let (startup_limit, operation_limit) = if options.interactive {
        (Duration::from_hours(24), Duration::from_hours(24))
    } else {
        (STARTUP_TIMEOUT, OPERATION_TIMEOUT)
    };
    let mut control = match accept(server, child, startup_limit) {
        Ok(control) => control,
        Err(reason) => return crashed(server, 0, &reason, log),
    };
    let driven = driven(capture);
    // A prefix operation that diverges ends with the error its call got, and
    // replay goes on, so a change in an earlier route does not hide the
    // target. `compare` then keeps only the verdicts that this cannot fake.
    let mut prefix_divergence = None;
    for operation in driven {
        let before = server.divergence_count();
        if let Err(error) = control.run(operation, operation_limit) {
            let reason = format!(
                "prefix operation {} ({}): {error}",
                operation.id, operation.name
            );
            return crashed(server, before, &reason, log);
        }
        if let Some(reason) = server.divergence_since(before) {
            prefix_divergence
                .get_or_insert(format!("{} ({}): {reason}", operation.id, operation.name));
        }
    }
    let end = run_target(server, capture, &mut control, child, log, operation_limit);
    control.shutdown();
    match prefix_divergence {
        Some(reason) => ReplayEnd::AfterPrefixDivergence {
            reason,
            end: Box::new(end),
        },
        None => end,
    }
}

fn run_target(
    server: &ReplayServer,
    capture: &Capture,
    control: &mut ControlChannel,
    child: &mut Child,
    log: &Path,
    limit: Duration,
) -> ReplayEnd {
    let before = server.divergence_count();
    let end = match control.run(&capture.target, limit) {
        Ok(ran) => ReplayEnd::Outcome {
            outcome: ran.outcome,
            handled: ran.handled,
            peak_memory_bytes: ran.peak_memory_bytes,
        },
        Err(error) => {
            let reason = format!("target {}: {error}", capture.target.id);
            let kind = wait_up_to(child, EXIT_GRACE).and_then(crash::kind_of);
            match kind {
                Some(kind) if server.divergence_since(before).is_none() => ReplayEnd::Exited {
                    kind,
                    detail: format!("{reason}\n--- app log (last lines) ---\n{}", log_tail(log)),
                },
                _ => crashed(server, before, &reason, log),
            }
        }
    };
    match server.divergence_since(before) {
        Some(reason) => ReplayEnd::Diverged(reason),
        None => end,
    }
}

/// Seeded replay: seeds after the startup, then runs the prefix and the
/// target, with operations that overlapped in the recording at the same
/// time, in recorded start order. Any call without a recording diverges.
fn drive_seeded(
    server: &ReplayServer,
    capture: &Capture,
    child: &mut Child,
    log: &Path,
    seeding: &dyn Seeding,
) -> ReplayEnd {
    let mut control = match accept(server, child, STARTUP_TIMEOUT) {
        Ok(control) => control,
        Err(reason) => return crashed(server, 0, &reason, log),
    };
    if let Err(reason) = seeding.seed() {
        control.shutdown();
        return ReplayEnd::Crashed(format!("seeding the database failed: {reason}"));
    }
    let mut operations: Vec<&Operation> = driven(capture).chain([&capture.target]).collect();
    operations.sort_by_key(|operation| operation.span.map(|span| span.start_us));
    server.keep_order(&operations);
    let mut running: Vec<(&OperationId, Option<Span>)> = Vec::new();
    let mut target = None;
    let mut wait_one = |running: &mut Vec<(&OperationId, Option<Span>)>,
                        control: &mut ControlChannel|
     -> Result<(), ServeError> {
        let (id, ran) = control.next_outcome(OPERATION_TIMEOUT)?;
        server.finished(&id);
        running.retain(|(running_id, _)| **running_id != id);
        if id == capture.target.id {
            target = Some(ran);
        }
        Ok(())
    };
    let mut result = Ok(());
    for operation in &operations {
        let overlaps =
            |span: Option<Span>| span.zip(operation.span).is_some_and(|(a, b)| a.overlaps(b));
        while result.is_ok()
            && !running.is_empty()
            && !running.iter().any(|(_, span)| overlaps(*span))
        {
            result = wait_one(&mut running, &mut control);
        }
        result = result.and_then(|()| control.start(operation));
        running.push((&operation.id, operation.span));
    }
    while result.is_ok() && !running.is_empty() {
        result = wait_one(&mut running, &mut control);
    }
    control.shutdown();
    if let Some(reason) = server.divergence() {
        return ReplayEnd::Diverged(reason);
    }
    match (result, target) {
        (Ok(()), Some(ran)) => ReplayEnd::Outcome {
            outcome: ran.outcome,
            handled: ran.handled,
            peak_memory_bytes: ran.peak_memory_bytes,
        },
        (Err(error), _) => crashed(server, 0, &format!("seeded replay: {error}"), log),
        (Ok(()), None) => crashed(server, 0, "seeded replay: the target gave no outcome", log),
    }
}

/// The prefix operations the CLI runs. A task runs inside its parent.
fn driven(capture: &Capture) -> impl Iterator<Item = &Operation> {
    capture.prefix.iter().filter(|operation| {
        matches!(
            operation.kind(),
            OperationKind::Http | OperationKind::Job | OperationKind::Cron
        )
    })
}

/// Waits for the control channel while checking that the app still runs.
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
        if server.divergence().is_some() {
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
    if let Some(divergence) = server.divergence_since(since) {
        return ReplayEnd::Diverged(divergence);
    }
    let tail = log_tail(log);
    if tail.is_empty() {
        ReplayEnd::Crashed(reason.to_owned())
    } else {
        ReplayEnd::Crashed(format!("{reason}\n--- app log (last lines) ---\n{tail}"))
    }
}

fn wait_up_to(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn log_tail(path: &Path) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let lines: Vec<String> = BufReader::new(file).lines().map_while(Result::ok).collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

fn random_token() -> String {
    let mut bytes = [0_u8; 16];
    // Without OS randomness the token is predictable, but the socket lives in
    // a private temporary directory, so only this user can reach it.
    let _ = getrandom::fill(&mut bytes);
    hex::encode(bytes)
}
