//! Windows: an AppContainer without network capabilities.

use std::process::ExitCode;

pub fn run_helper(_args: &[String]) -> ExitCode {
    eprintln!("error: sandbox: the AppContainer sandbox is not built yet");
    ExitCode::from(126)
}
