//! Builds the user app and replays one capture against it.
//!
//! Replay starts the app with `REPROIT_MODE=replay` inside the sandbox. The
//! engine serves the startup effects while the app boots. Then the CLI runs
//! the prefix operations, then the target, over the control channel, and
//! reads the target's outcome.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::ReplayEnd;
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::{ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayServer, ServeError};
use reproit_record::{Capture, CrashKind, OperationId, OperationKind};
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
const KEPT_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SystemRoot",
    "SystemDrive",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
    "COMSPEC",
    "WINDIR",
    "NODE_OPTIONS",
];

/// Runs `[app] build` with the shell, if it is set.
pub fn build(project: &Project) -> Result<(), CliError> {
    let Some(build) = &project.config.app.build else {
        return Ok(());
    };
    let mut command = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", build]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", build]);
        command
    };
    let status = command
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

/// Replays `capture` once and reports how it ended.
pub fn replay(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
) -> Result<ReplayEnd, CliError> {
    let dir = tempfile::Builder::new()
        .prefix("reproit-")
        .tempdir()
        .map_err(|e| CliError::io("temporary directory", &e))?;
    let socket = dir.path().join("r.sock");
    let token = random_token();
    let mut matcher = Matcher::new(capture);
    for item in &options.overrides {
        matcher
            .set_result(&item.operation, item.seq, item.result.clone())
            .map_err(CliError::Usage)?;
    }
    let server = ReplayServer::bind(&socket, token.clone(), matcher)
        .map_err(|e| CliError::Replay(e.to_string()))?;
    let log_path = dir.path().join("app.log");
    let mut child = start(project, options, dir.path(), &socket, &token, &log_path)?;
    let end = drive(&server, capture, options, &mut child, &log_path);
    stop(&mut child);
    Ok(match server.divergence() {
        Some(reason) => ReplayEnd::Diverged(reason),
        None => end,
    })
}

fn start(
    project: &Project,
    options: &ReplayOptions,
    dir: &Path,
    socket: &Path,
    token: &str,
    log: &Path,
) -> Result<Child, CliError> {
    let mut argv = project
        .config
        .app
        .start_argv()
        .map_err(|e| CliError::Config(e.to_string()))?;
    argv.splice(1..1, options.program_args.iter().cloned());
    argv.splice(0..0, options.launcher.iter().cloned());
    let sandboxed = sandbox::command(&argv, dir, &project.root, options.sandbox)?;
    // The debugger runs outside the sandbox and starts the sandboxed app.
    let mut command = match options.wrapper.split_first() {
        None => sandboxed,
        Some((debugger, debugger_args)) => {
            let mut wrapped = std::process::Command::new(debugger);
            wrapped
                .args(debugger_args)
                .arg(sandboxed.get_program())
                .args(sandboxed.get_args());
            wrapped
        }
    };
    // The app sees only what it needs to start. A hooked read returns the
    // recorded mask, and an unhooked read finds no real secret.
    command.env_clear();
    for name in KEPT_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .current_dir(&project.root)
        .env(ENV_MODE, "replay")
        .env(ENV_SOCKET, socket)
        .env(ENV_TOKEN, token)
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
        Err(reason) => return crashed(server, &reason, log),
    };
    let driven = capture.prefix.iter().filter(|operation| {
        matches!(
            operation.kind(),
            OperationKind::Http | OperationKind::Job | OperationKind::Cron
        )
    });
    for operation in driven {
        if let Err(error) = control.run(operation, operation_limit) {
            return crashed(
                server,
                &format!("prefix operation {}: {error}", operation.id),
                log,
            );
        }
        if server.divergence().is_some() {
            return ReplayEnd::Diverged(server.divergence().unwrap_or_default());
        }
    }
    let end = match control.run(&capture.target, operation_limit) {
        Ok(ran) => ReplayEnd::Outcome {
            outcome: ran.outcome,
            handled: ran.handled,
            peak_memory_bytes: ran.peak_memory_bytes,
        },
        Err(error) => {
            let reason = format!("target {}: {error}", capture.target.id);
            match exit_kind(child) {
                Some(kind) if server.divergence().is_none() => ReplayEnd::Exited {
                    kind,
                    detail: format!("{reason}\n--- app log (last lines) ---\n{}", log_tail(log)),
                },
                _ => crashed(server, &reason, log),
            }
        }
    };
    control.shutdown();
    end
}

/// Waits for the control channel while checking that the app still runs.
fn accept(
    server: &ReplayServer,
    child: &mut Child,
    limit: Duration,
) -> Result<reproit_engine::serve::ControlChannel, String> {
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

fn crashed(server: &ReplayServer, reason: &str, log: &Path) -> ReplayEnd {
    if let Some(divergence) = server.divergence() {
        return ReplayEnd::Diverged(divergence);
    }
    let tail = log_tail(log);
    if tail.is_empty() {
        ReplayEnd::Crashed(reason.to_owned())
    } else {
        ReplayEnd::Crashed(format!("{reason}\n--- app log (last lines) ---\n{tail}"))
    }
}

/// How the app ended, when it ended abnormally within the exit grace time.
fn exit_kind(child: &mut Child) -> Option<CrashKind> {
    let deadline = Instant::now() + EXIT_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return crash::kind_of(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn stop(child: &mut Child) {
    let deadline = Instant::now() + EXIT_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn log_tail(path: &Path) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let lines: Vec<String> = BufReader::new(file).lines().map_while(Result::ok).collect();
    let start = lines.len().saturating_sub(LOG_TAIL_LINES);
    lines[start..].join("\n")
}

fn random_token() -> String {
    let mut bytes = [0_u8; 16];
    // Without OS randomness the token is predictable, but the socket lives in
    // a private temporary directory, so only this user can reach it.
    let _ = getrandom::fill(&mut bytes);
    hex::encode(bytes)
}
