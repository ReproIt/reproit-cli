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
mod sandbox;
mod seeded;
mod sink;
mod supervise;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::commands::{bugs, check, fix, init, keep, mcp, remove, run};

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
    /// List failure groups, newest first, with counts and routes.
    Bugs(bugs::Args),
    /// Replay one capture, print its verdict, and show what separates it
    /// from a success.
    Fix(fix::Args),
    /// Keep a capture as a check in reproit/kept/. --route, --set, --file,
    /// and --answer translate it to a reworked API first.
    Keep(keep::Args),
    /// Replay kept checks or captures and compare their outcomes.
    #[command(after_help = check::FAILS)]
    Check(check::Args),
    /// Remove a kept check or a raw capture.
    Remove(remove::Args),
    /// Run the app as a child and report its crashes. Optional: use it only
    /// when a crash must upload even if the app never starts again.
    Run(run::Args),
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
        Command::Bugs(args) => bugs::run(args, cli.json),
        Command::Fix(args) => fix::run(args, cli.json),
        Command::Keep(args) => keep::run(args, cli.json),
        Command::Check(args) => check::run(args, cli.json),
        Command::Remove(args) => remove::run(args, cli.json),
        Command::Run(args) => run::run(args),
        Command::Mcp => mcp::run(),
    };
    result.unwrap_or_else(|error| {
        eprintln!("error: {error}");
        ExitCode::from(2)
    })
}
