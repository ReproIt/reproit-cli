//! `reproit debug`: replays one capture under a debugger. Replay is
//! deterministic, so every rerun reaches the same point.
//!
//! - Rust: `lldb` (macOS), `gdb` (Linux), or `cdb` (Windows) starts the
//!   sandboxed app. `REPROIT_DEBUGGER` picks another one.
//! - Node.js: the app runs with `node --inspect`. The inspector needs a TCP
//!   port, so a Node.js app is debugged without the network sandbox, and the
//!   result is labeled `unsandboxed`.
//! - `--rr` records the replay with rr (Linux). Debug it later with
//!   `rr replay`.
//! - `--set effect.<seq>.result=<json>` changes one recorded effect of the
//!   target. `<operation>.effect.<seq>.result=<json>` changes one of another
//!   operation.

use std::process::ExitCode;

use reproit_engine::compare::compare;
use reproit_record::OperationId;
use serde_json::Value;

use crate::app::{self, Override, ReplayOptions};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

// Each flag is one independent command-line switch.
#[allow(clippy::struct_excessive_bools)]
#[derive(clap::Args, Debug)]
pub struct Args {
    pub id: String,
    /// Change one recorded effect: `effect.<seq>.result=<json>`.
    #[arg(long = "set")]
    pub set: Vec<String>,
    /// Record the replay with rr (Linux only).
    #[arg(long)]
    pub rr: bool,
    /// Run without a debugger: only the perturbation and the verdict.
    #[arg(long)]
    pub no_debugger: bool,
    #[arg(long)]
    pub no_sandbox: bool,
    #[arg(long)]
    pub no_build: bool,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let (capture, _) = sink::load(&project, &args.id)?;
    let overrides = args
        .set
        .iter()
        .map(|text| parse_override(text, &capture.target.id))
        .collect::<Result<Vec<_>, _>>()?;
    if !args.no_build {
        app::build(&project)?;
    }
    let start = project
        .config
        .app
        .start_argv()
        .map_err(|e| CliError::Config(e.to_string()))?;
    let is_node = is_node(&start[0]);
    let mut options = ReplayOptions {
        sandbox: !args.no_sandbox && !is_node,
        overrides,
        interactive: true,
        ..ReplayOptions::default()
    };
    if args.rr {
        if !cfg!(target_os = "linux") {
            return Err(CliError::Usage("--rr needs Linux".into()));
        }
        // rr runs inside the sandbox, so the trace starts at the app itself.
        options.launcher = vec!["rr".into(), "record".into()];
    } else if is_node && !args.no_debugger {
        options.program_args = vec!["--inspect=127.0.0.1:9229".into()];
    } else if !args.no_debugger {
        options.wrapper = debugger()?;
    }
    let end = app::replay(&project, &capture, &options)?;
    let comparison = compare(&capture, &end, &project.config.compare.ignore);
    if json {
        let report = serde_json::json!({
            "id": capture.id,
            "verdict": comparison.verdict,
            "detail": comparison.detail,
            "sandboxed": options.sandbox,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        let label = if options.sandbox {
            ""
        } else {
            " (unsandboxed)"
        };
        println!(
            "{} {}{label}: {}",
            capture.id, comparison.verdict, comparison.detail
        );
        if args.rr {
            println!("debug the recording with `rr replay`");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn is_node(program: &str) -> bool {
    let name = std::path::Path::new(program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    name == "node"
}

/// The debugger command that takes the program and its arguments next.
fn debugger() -> Result<Vec<String>, CliError> {
    if let Ok(custom) = std::env::var("REPROIT_DEBUGGER") {
        return reproit_record::config::shell_split(&custom)
            .map_err(|e| CliError::Usage(e.to_string()));
    }
    let wrapper: &[&str] = if cfg!(target_os = "macos") {
        &["lldb", "--"]
    } else if cfg!(windows) {
        // -o: also debug the app, which the sandbox helper starts.
        &["cdb", "-o"]
    } else {
        &["gdb", "--args"]
    };
    Ok(wrapper.iter().map(|part| (*part).to_owned()).collect())
}

/// `effect.<seq>.result=<json>`, or `<operation>.effect.<seq>.result=<json>`.
pub fn parse_override(text: &str, target: &OperationId) -> Result<Override, CliError> {
    let usage = || {
        CliError::Usage(format!(
            "--set {text:?}: expected effect.<seq>.result=<json>"
        ))
    };
    let (path, json) = text.split_once('=').ok_or_else(usage)?;
    let (operation, rest) = match path.rsplit_once(".effect.") {
        Some((operation, rest)) => {
            let id = OperationId::try_from(operation.to_owned()).map_err(CliError::Usage)?;
            (id, rest)
        }
        None => (
            target.clone(),
            path.strip_prefix("effect.").ok_or_else(usage)?,
        ),
    };
    let seq = rest
        .strip_suffix(".result")
        .and_then(|seq| seq.parse::<u32>().ok())
        .ok_or_else(usage)?;
    let result: Value = serde_json::from_str(json)
        .map_err(|e| CliError::Usage(format!("--set {text:?}: the value is not JSON: {e}")))?;
    Ok(Override {
        operation,
        seq,
        result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse() {
        let target = OperationId::try_from("h3".to_owned()).unwrap();
        let parsed = parse_override("effect.12.result={\"ok\":1}", &target).unwrap();
        assert_eq!((parsed.operation.as_str(), parsed.seq), ("h3", 12));
        let other = parse_override("h1.effect.0.result=null", &target).unwrap();
        assert_eq!(other.operation.as_str(), "h1");
        assert!(parse_override("effect.x.result=1", &target).is_err());
        assert!(parse_override("effect.1.result=not json", &target).is_err());
    }
}
