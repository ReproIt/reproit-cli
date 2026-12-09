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

use clap::{CommandFactory, Parser, Subcommand};
use reproit_record::CaptureId;

use crate::commands::{bugs, check, init, keep, mcp, remove, replay};
use crate::error::CliError;

/// `reproit --version` names the build (`build.rs`), so a user can tell which CLI runs (trial 15).
const VERSION: &str = concat!(
    env!("REPROIT_BUILD_VERSION"),
    " (build ",
    env!("REPROIT_BUILD_ID"),
    ")"
);

/// Replay production failures and successes locally.
///
/// `reproit <id>` replays one capture, prints its verdict, and shows what
/// separates it from a success. Run it again after each edit.
#[derive(Parser, Debug)]
#[command(name = "reproit", bin_name = "reproit", verbatim_doc_comment)]
#[command(version = VERSION, subcommand_negates_reqs = true, arg_required_else_help = true)]
#[command(override_usage = "reproit [OPTIONS] <ID>\n       reproit [--json] <COMMAND>")]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    // The replay command is the bare ID (decision 344).
    /// A capture or kept check ID, a unique ID prefix, or an error identity
    /// from `reproit bugs`.
    #[arg(required = true)]
    id: Option<String>,
    #[command(flatten)]
    replay: replay::Flags,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Set up Repro It in a project.
    Init(init::Args),
    /// List failure groups, newest first, with counts and routes.
    Bugs(bugs::Args),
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
    // Before clap: `reproit fix <id>` would else read `fix` as the ID and
    // report the real ID as an unexpected argument.
    let first = args.get(1).filter(|arg| !arg.starts_with('-'));
    let result = match first.map(|arg| replay_target(arg)) {
        Some(Err(error)) => Err(error),
        _ => run(Cli::parse()),
    };
    let code = result.unwrap_or_else(|error| {
        eprintln!("error: {}", error.masked());
        ExitCode::from(2)
    });
    stdout::finish(code)
}

fn run(cli: Cli) -> Result<ExitCode, CliError> {
    let json = cli.json;
    match (cli.command, cli.id) {
        (Some(_), Some(id)) => Err(CliError::Usage(format!(
            "give a command or the capture ID {id:?}, not both"
        ))),
        (Some(Command::Init(args)), None) => init::run(&args, json, init::Prompt::of_stdin()),
        (Some(Command::Bugs(args)), None) => bugs::run(&args, json),
        (Some(Command::Keep(args)), None) => keep::run(&args, json),
        (Some(Command::Check(args)), None) => check::run(&args, json),
        (Some(Command::Remove(args)), None) => remove::run(&args, json),
        (Some(Command::Mcp), None) => mcp::run(),
        (None, Some(id)) => {
            replay_target(&id)?;
            let flags = cli.replay;
            replay::run(&replay::Args { id, flags }, json)
        }
        (None, None) => Err(CliError::Usage(not_a_command("nothing"))),
    }
}

/// The command names, with clap's `help`.
fn command_names() -> Vec<String> {
    let names = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_owned())
        .collect();
    [names, vec!["help".to_owned()]].concat()
}

/// A first word that is a command name runs that command. Any other word is
/// replayed, and must be an ID, a unique ID prefix, or an error identity. So a
/// mistyped command such as `reproit fxi` stops here with the list.
fn replay_target(word: &str) -> Result<(), CliError> {
    let names = command_names();
    let replayable = replay::is_identity(word) || CaptureId::try_from(word.to_owned()).is_ok();
    if names.iter().any(|name| name == word) || replayable {
        return Ok(());
    }
    Err(CliError::Usage(not_a_command(&format!("{word:?}"))))
}

fn not_a_command(given: &str) -> String {
    let names = command_names();
    let names = names.iter().filter(|name| *name != "help");
    let names: Vec<&str> = names.map(String::as_str).collect();
    format!(
        "{given} is not a command or a capture ID. The commands are {}. To replay a capture, \
         run `reproit <id>` with an ID from `reproit bugs`, such as f-1796315793721-1a",
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decision 344: no command name is a capture ID, so `reproit <id>` never
    /// takes the place of a command, and every command name runs its command.
    #[test]
    fn no_command_name_is_a_capture_id() {
        let names = command_names();
        for name in ["init", "bugs", "keep", "check", "remove", "mcp", "help"] {
            assert!(names.iter().any(|known| known == name), "{name}");
        }
        for name in &names {
            assert!(CaptureId::try_from(name.clone()).is_err(), "{name}");
            assert!(!replay::is_identity(name), "{name}");
            assert!(replay_target(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_word_that_is_neither_is_refused_with_the_commands() {
        for word in ["fix", "fxi", "replay", "../x", "f-"] {
            let error = replay_target(word).unwrap_err().to_string();
            assert!(
                error.contains("is not a command or a capture ID"),
                "{error}"
            );
            assert!(
                error.contains("init, bugs, keep, check, remove, mcp"),
                "{error}"
            );
        }
        for target in ["f-1796315793721-1a", "s-17", "0123456789abcdef"] {
            assert!(replay_target(target).is_ok(), "{target}");
        }
    }
}
