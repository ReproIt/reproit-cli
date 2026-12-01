//! One file per command, plus `minimize`, which `keep` uses.

pub mod check;
pub mod debug;
pub mod diff;
pub mod init;
pub mod keep;
pub mod list;
pub mod mcp;
pub mod minimize;
pub mod port;
pub mod prune;
pub mod remove;
pub mod run;
pub mod triage;
pub mod want;

/// Prints the output of a command: `value` as JSON with `--json`, else
/// `text`. Scripts read the JSON, and `mcp` returns the same values.
pub fn print<T: serde::Serialize>(json: bool, value: &T, text: impl FnOnce(&T)) {
    if json {
        let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
        println!("{pretty}");
    } else {
        text(value);
    }
}
