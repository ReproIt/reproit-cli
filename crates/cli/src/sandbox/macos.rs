//! macOS: a `sandbox-exec` profile that denies all network access except
//! Unix sockets inside the replay directory.

use std::path::Path;
use std::process::Command;

use crate::error::CliError;

pub fn command(argv: &[String], replay_dir: &Path) -> Result<Command, CliError> {
    // The sandbox matches real paths: /var is a link to /private/var.
    let dir = replay_dir
        .canonicalize()
        .map_err(|e| CliError::Sandbox(format!("replay directory: {e}")))?;
    let dir = dir
        .to_str()
        .filter(|text| !text.contains('"') && !text.contains('\\'))
        .ok_or_else(|| CliError::Sandbox("replay directory path cannot be quoted".into()))?;
    let profile = format!(
        "(version 1)\n(allow default)\n(deny network*)\n\
         (allow network* (remote unix-socket (subpath \"{dir}\")))\n\
         (allow network* (local unix-socket (subpath \"{dir}\")))\n"
    );
    if !Path::new("/usr/bin/sandbox-exec").exists() {
        return Err(CliError::Sandbox("/usr/bin/sandbox-exec is missing".into()));
    }
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.arg("-p").arg(profile).args(argv);
    Ok(command)
}
