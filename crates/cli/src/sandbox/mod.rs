//! Runs the app with no network. The app reaches the outside only through
//! the replay channel in the replay directory (decision 338). Each host has
//! its own mechanism, and none needs privileges.

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::error::CliError;

#[cfg(any(windows, test))]
mod packages;
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows::run_helper as platform_helper;

/// The hidden subcommand that applies the sandbox in a helper, then starts the app.
pub const HELPER: &str = "__sandbox";

/// The command that starts `argv` in the sandbox, or without it when
/// `enabled` is false. `replay_dir` holds the replay socket.
pub fn command(
    argv: &[String],
    replay_dir: &Path,
    project_root: &Path,
    enabled: bool,
) -> Result<Command, CliError> {
    let Some((program, program_args)) = argv.split_first() else {
        return Err(CliError::Config("[app] start is empty".into()));
    };
    if !enabled {
        let mut command = Command::new(program);
        command.args(program_args);
        return Ok(command);
    }
    if cfg!(not(any(target_os = "macos", target_os = "linux", windows))) {
        let reason = "this operating system has no replay sandbox";
        return Err(CliError::Sandbox(reason.into()));
    }
    let exe = std::env::current_exe().map_err(|e| CliError::Sandbox(e.to_string()))?;
    let mut command = Command::new(exe);
    command.arg(HELPER).arg(replay_dir).arg(project_root);
    command.arg("--").args(argv);
    Ok(command)
}

/// The helper. `args`: the replay directory, the project root, `--`, then the app argv.
pub fn run_helper(args: &[String]) -> ExitCode {
    if let [dir, root, separator, app @ ..] = args
        && separator == "--"
        && !app.is_empty()
    {
        return platform_helper(Path::new(dir), Path::new(root), app);
    }
    eprintln!("error: sandbox helper: expected <replay dir> <project root> -- <program>");
    ExitCode::from(2)
}

/// Applies the sandbox to this process, then replaces it with the app, so
/// the app and every process it starts keep the sandbox.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn platform_helper(replay_dir: &Path, _: &Path, argv: &[String]) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    if let Err(reason) = platform::apply(replay_dir) {
        eprintln!("error: sandbox: {reason}");
        return ExitCode::from(126);
    }
    let error = Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("error: sandbox: cannot start {}: {error}", argv[0]);
    ExitCode::from(127)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_helper(_: &Path, _: &Path, _: &[String]) -> ExitCode {
    eprintln!("error: the sandbox helper is not used on this operating system");
    ExitCode::from(2)
}
