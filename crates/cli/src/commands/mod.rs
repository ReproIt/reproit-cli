//! One file per command. `keep` uses `minimize`, `port`, `fresh`, and
//! `review`. `init` uses `coverage`, `file_reads`, and `rust_edits`.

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

/// Text from a replay or a capture with its personal data masked, for
/// output: the guard after redaction at the source (decision 241).
pub fn masked(text: &str) -> String {
    reproit_engine::buffer::rules_redactor().masked_text(text)
}
