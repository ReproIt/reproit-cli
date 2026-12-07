//! Runs the app with no network. The only allowed socket is the replay
//! socket in the replay directory. Each host has its own mechanism, and none
//! needs privileges.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use crate::error::CliError;

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows::run_helper as platform_helper;

/// The hidden subcommand that applies the sandbox in a helper process and
/// then starts the app.
pub const HELPER: &str = "__sandbox";

/// The command line that starts `argv` in the sandbox, or without it when
/// `enabled` is false. `replay_dir` holds the replay socket.
pub fn command(
    argv: &[String],
    replay_dir: &Path,
    project_root: &Path,
    enabled: bool,
) -> Result<Vec<OsString>, CliError> {
    if argv.is_empty() {
        return Err(CliError::Config("[app] start is empty".into()));
    }
    let app = argv.iter().map(OsString::from);
    if !enabled {
        return Ok(app.collect());
    }
    if cfg!(not(any(target_os = "macos", target_os = "linux", windows))) {
        let reason = "this operating system has no replay sandbox";
        return Err(CliError::Sandbox(reason.into()));
    }
    let exe = std::env::current_exe().map_err(|e| CliError::Sandbox(e.to_string()))?;
    let mut line = vec![exe.into_os_string(), HELPER.into(), replay_dir.into()];
    line.extend([project_root.into(), "--".into()]);
    Ok(line.into_iter().chain(app).collect())
}

/// The helper. `args`: the replay directory, the project root, `--`, then
/// the app argv.
pub fn run_helper(args: &[String]) -> ExitCode {
    match args {
        [dir, root, separator, app @ ..] if separator == "--" && !app.is_empty() => {
            platform_helper(Path::new(dir), Path::new(root), app)
        }
        _ => {
            eprintln!("error: sandbox helper: expected <replay dir> <project root> -- <program>");
            ExitCode::from(2)
        }
    }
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
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("error: sandbox: cannot start {}: {error}", argv[0]);
    ExitCode::from(127)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_helper(_: &Path, _: &Path, _: &[String]) -> ExitCode {
    eprintln!("error: the sandbox helper is not used on this operating system");
    ExitCode::from(2)
}
