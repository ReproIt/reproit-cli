//! The `reproit` command: `config` finds the project, `sink` reads captures,
//! `app` replays a capture in the `sandbox`, and `commands` combine them.

mod answer;
mod app;
mod commands;
mod config;
mod crash;
mod error;
mod key_file;
mod proof;
mod sandbox;
mod seeded;
mod sink;
mod stdout;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::commands::{bugs, check, fix, init, keep, mcp, remove};

/// `reproit --version` names the build, set by `build.rs`, so a user can tell
/// which CLI runs (trial 15 ran a build that did not match the docs).
const VERSION: &str = concat!(
    env!("REPROIT_BUILD_VERSION"),
    " (build ",
    env!("REPROIT_BUILD_ID"),
    ")"
);

/// Replay production failures and successes locally.
#[derive(Parser, Debug)]
#[command(name = "reproit", bin_name = "reproit", verbatim_doc_comment)]
#[command(version = VERSION)]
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
    /// Keep a capture as a check in reproit/kept/. --route, --set, and
    /// --answer translate it to a reworked API first.
    Keep(keep::Args),
    /// Replay kept checks or captures and compare their outcomes.
    #[command(after_help = check::FAILS)]
    Check(check::Args),
    /// Remove a kept check or a raw capture.
    Remove(remove::Args),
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
        Command::Init(args) => init::run(args, cli.json, init::Prompt::of_stdin()),
        Command::Bugs(args) => bugs::run(args, cli.json),
        Command::Fix(args) => fix::run(args, cli.json),
        Command::Keep(args) => keep::run(args, cli.json),
        Command::Check(args) => check::run(args, cli.json),
        Command::Remove(args) => remove::run(args, cli.json),
        Command::Mcp => mcp::run(),
    };
    let code = result.unwrap_or_else(|error| {
        eprintln!("error: {}", error.masked());
        ExitCode::from(2)
    });
    stdout::finish(code)
}
