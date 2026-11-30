//! The `reproit` command.
//!
//! Flow: `config` finds the project, `sink` reads captures, `app` builds the
//! user app and replays a capture inside the `sandbox`, and each command in
//! `commands` combines them. Every command prints machine-readable output
//! with `--json`.

mod config;
mod crash;
mod error;
mod pressure;
mod sink;

mod app;
mod sandbox;
mod supervise;

mod commands;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::commands::{check, debug, init, keep, list, mcp, port, remove, run, triage};

#[derive(Parser, Debug)]
#[command(
    name = "reproit",
    version,
    about = "Replay production failures and successes locally."
)]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Set up Repro It in a project.
    Init(init::Args),
    /// List captures in the sink.
    List(list::Args),
    /// Replay kept checks or captures and compare their outcomes.
    Check(check::Args),
    /// Keep a capture as a check in reproit/kept/.
    Keep(keep::Args),
    /// Replay one capture under a debugger.
    Debug(debug::Args),
    /// Translate a check to a reworked API.
    Port(port::Args),
    /// Remove a kept check or a raw capture.
    Remove(remove::Args),
    /// Group failures by error identity, or update one group.
    Triage(triage::Args),
    /// Run the app as a child and report its crashes. Use it as the entry
    /// point in a Dockerfile or a systemd unit.
    Run(run::Args),
    /// Serve the CLI operations to agents over MCP on stdio.
    Mcp,
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(sandbox::HELPER) {
        return run_sandbox_helper(&args.split_off(2));
    }
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Init(args) => init::run(args, cli.json),
        Command::List(args) => list::run(args, cli.json),
        Command::Check(args) => check::run(args, cli.json),
        Command::Keep(args) => keep::run(args, cli.json),
        Command::Debug(args) => debug::run(args, cli.json),
        Command::Port(args) => port::run(args, cli.json),
        Command::Remove(args) => remove::run(args, cli.json),
        Command::Triage(args) => triage::run(args, cli.json),
        Command::Run(args) => run::run(args),
        Command::Mcp => mcp::run(),
    };
    result.unwrap_or_else(|error| {
        eprintln!("error: {error}");
        ExitCode::from(2)
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn run_sandbox_helper(args: &[String]) -> ExitCode {
    sandbox::run_helper(args)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn run_sandbox_helper(_: &[String]) -> ExitCode {
    eprintln!("error: the sandbox helper is not used on this operating system");
    ExitCode::from(2)
}
