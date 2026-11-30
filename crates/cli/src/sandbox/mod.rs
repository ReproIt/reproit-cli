//! Runs the app with no network. The only allowed socket is the replay
//! socket in the replay directory. Each host has its own mechanism, and none
//! needs privileges.

use std::path::Path;
use std::process::Command;

use crate::error::CliError;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::run_helper;
#[cfg(windows)]
pub use windows::run_helper;

/// The hidden subcommand that applies the sandbox in a helper process and
/// then starts the app (Linux and Windows).
pub const HELPER: &str = "__sandbox";

/// The command that starts `argv` in the sandbox, or without it when
/// `enabled` is false. `replay_dir` holds the replay socket.
pub fn command(
    argv: &[String],
    replay_dir: &Path,
    project_root: &Path,
    enabled: bool,
) -> Result<Command, CliError> {
    let (program, program_args) = argv
        .split_first()
        .ok_or_else(|| CliError::Config("[app] start is empty".into()))?;
    if !enabled {
        let mut command = Command::new(program);
        command.args(program_args);
        return Ok(command);
    }
    platform_command(argv, replay_dir, project_root)
}

#[cfg(target_os = "macos")]
fn platform_command(
    argv: &[String],
    replay_dir: &Path,
    _project_root: &Path,
) -> Result<Command, CliError> {
    macos::command(argv, replay_dir)
}

#[cfg(any(target_os = "linux", windows))]
fn platform_command(
    argv: &[String],
    replay_dir: &Path,
    project_root: &Path,
) -> Result<Command, CliError> {
    let exe = std::env::current_exe().map_err(|e| CliError::Sandbox(e.to_string()))?;
    let mut command = Command::new(exe);
    command
        .arg(HELPER)
        .arg(replay_dir)
        .arg(project_root)
        .arg("--")
        .args(argv);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_command(_: &[String], _: &Path, _: &Path) -> Result<Command, CliError> {
    Err(CliError::Sandbox(
        "this operating system has no replay sandbox".into(),
    ))
}
