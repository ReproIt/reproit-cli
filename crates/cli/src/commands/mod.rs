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

/// Prints the `--json` output of a command. Scripts read it, and `mcp`
/// returns the same values.
pub fn print_json(value: &impl serde::Serialize) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}
