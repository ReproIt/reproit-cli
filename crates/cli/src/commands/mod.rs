//! One file per command, plus `minimize`, which `keep` uses.

use std::process::ExitCode;

pub mod check;
pub mod coverage;
pub mod debug;
pub mod diff;
pub mod file_reads;
pub mod fresh;
pub mod init;
pub mod keep;
pub mod list;
pub mod mcp;
pub mod minimize;
pub mod port;
pub mod prune;
pub mod remove;
pub mod retention;
pub mod review;
pub mod run;
pub mod rust_edits;
pub mod triage;
pub mod want;

/// Prints the output of a command: `value` as JSON with `--json`, else
/// `text`. Scripts read the JSON, and `mcp` returns the same values. Gives
/// the exit code of a command that succeeded.
pub fn print<T: serde::Serialize>(json: bool, value: &T, text: impl FnOnce(&T)) -> ExitCode {
    if json {
        let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
        println!("{pretty}");
    } else {
        text(value);
    }
    ExitCode::SUCCESS
}
