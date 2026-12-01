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

use reproit_engine::compare::Comparison;
use reproit_record::{OperationId, config::shell_split};
use serde_json::Value;

use crate::app::{self, Override, ReplayFlags};
use crate::commands::{check, print};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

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
    #[command(flatten)]
    pub replay: ReplayFlags,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let (capture, _) = sink::load(&project, &args.id)?;
    let target = &capture.target.id;
    let overrides = args.set.iter().map(|text| parse_override(text, target));
    let overrides = overrides.collect::<Result<Vec<_>, _>>()?;
    let mut replay = args.replay.prepare(&project)?;
    let is_node = app::is_node(&project.start_argv()?[0]);
    replay.sandbox &= !is_node;
    replay.overrides = overrides;
    replay.interactive = true;
    if args.rr {
        if !cfg!(target_os = "linux") {
            return Err(CliError::Usage("--rr needs Linux".into()));
        }
        // rr runs inside the sandbox, so the trace starts at the app itself.
        replay.launcher = vec!["rr".into(), "record".into()];
    } else if is_node && !args.no_debugger {
        replay.program_args = vec!["--inspect=127.0.0.1:9229".into()];
    } else if !args.no_debugger {
        replay.wrapper = debugger()?;
    }
    let (_, Comparison { verdict, detail }) = replay.run(&capture)?;
    let (id, sandboxed) = (&capture.id, replay.sandbox);
    let report = serde_json::json!({
        "id": id, "verdict": verdict, "detail": detail, "sandboxed": sandboxed,
    });
    print(json, &report, |_| {
        let label = check::sandbox_label(sandboxed);
        println!("{id} {verdict}{label}: {detail}");
        if args.rr {
            println!("debug the recording with `rr replay`");
        }
    });
    Ok(ExitCode::SUCCESS)
}

/// The debugger command that takes the program and its arguments next.
fn debugger() -> Result<Vec<String>, CliError> {
    if let Ok(custom) = std::env::var("REPROIT_DEBUGGER") {
        return shell_split(&custom).map_err(|e| CliError::Usage(e.to_string()));
    }
    let wrapper: [&str; 2] = if cfg!(target_os = "macos") {
        ["lldb", "--"]
    } else if cfg!(windows) {
        // -o: also debug the app, which the sandbox helper starts.
        ["cdb", "-o"]
    } else {
        ["gdb", "--args"]
    };
    Ok(wrapper.map(str::to_owned).to_vec())
}

/// `effect.<seq>.result=<json>`, or `<operation>.effect.<seq>.result=<json>`.
pub fn parse_override(text: &str, target: &OperationId) -> Result<Override, CliError> {
    const FORM: &str = "effect.<seq>.result=<json>";
    let (path, result) = split_set(text, FORM)?;
    let (operation, rest) = match path.rsplit_once(".effect.") {
        Some((operation, rest)) => (OperationId::try_from(operation.to_owned()), Some(rest)),
        None => (Ok(target.clone()), path.strip_prefix("effect.")),
    };
    let operation = operation.map_err(CliError::Usage)?;
    let seq = rest.and_then(|rest| rest.strip_suffix(".result")?.parse::<u32>().ok());
    let seq = seq.ok_or_else(|| set_error(text, &format!("expected {FORM}")))?;
    Ok(Override {
        operation,
        seq,
        result,
    })
}

fn set_error(text: &str, why: &str) -> CliError {
    CliError::Usage(format!("--set {text:?}: {why}"))
}

/// Splits a `--set` value at `=` and reads the JSON after it. `form` is the
/// expected shape, for the error. `debug` and `port` share it.
pub fn split_set<'a>(text: &'a str, form: &str) -> Result<(&'a str, Value), CliError> {
    let shape = || set_error(text, &format!("expected {form}"));
    let (path, json) = text.split_once('=').ok_or_else(shape)?;
    let value = serde_json::from_str(json);
    let value = value.map_err(|e| set_error(text, &format!("the value is not JSON: {e}")))?;
    Ok((path, value))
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
