//! One file per command, and the parts that commands use: `keep` uses
//! `minimize`, `port`, `fresh`, and `review`, and `init` uses `coverage`,
//! `file_reads`, and `rust_edits`.

use std::process::ExitCode;

pub mod bugs;
pub mod check;
pub mod coverage;
pub mod file_reads;
pub mod fix;
pub mod fresh;
pub mod init;
pub mod keep;
pub mod mcp;
pub mod minimize;
pub mod port;
pub mod remove;
pub mod retention;
pub mod review;
pub mod run;
pub mod rust_edits;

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
