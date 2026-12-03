//! The `reproit` command.
//!
//! Flow: `config` finds the project, `sink` reads captures, `app` builds the
//! user app and replays a capture inside the `sandbox`, and each command in
//! `commands` combines them. Every command prints machine-readable output
//! with `--json`.

mod answer;
mod app;
mod commands;
mod config;
mod crash;
mod error;
mod pressure;
mod sandbox;
mod seeded;
mod sink;
mod supervise;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::commands::{
    check, debug, diff, init, keep, list, mcp, port, prune, remove, run, triage, want,
};

/// Replay production failures and successes locally.
#[derive(Parser, Debug)]
#[command(name = "reproit", bin_name = "reproit", version, verbatim_doc_comment)]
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
    #[command(after_help = check::FAILS)]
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
    /// Show what separates failures from successes of the same route.
    Diff(diff::Args),
    /// Run the app as a child and report its crashes. Use it as the entry
    /// point in a Dockerfile or a systemd unit.
    Run(run::Args),
    /// Ask the running instances for a past request by its request ID.
    #[command(after_help = want::EXIT_CODES)]
    Want(want::Args),
    /// Delete expired captures from the sink.
    Prune(prune::Args),
    /// Serve the CLI operations to agents over MCP on stdio.
    Mcp,
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(sandbox::HELPER) {
        return sandbox::run_helper(&args.split_off(2));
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
        Command::Diff(args) => diff::run(args, cli.json),
        Command::Run(args) => run::run(args),
        Command::Want(args) => want::run(args, cli.json),
        Command::Prune(args) => prune::run(args, cli.json),
        Command::Mcp => mcp::run(),
    };
    result.unwrap_or_else(|error| {
        eprintln!("error: {error}");
        ExitCode::from(2)
    })
}
