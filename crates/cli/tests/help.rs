//! The README and `--help` agree: each `reproit <command> --flag` that the
//! README shows is listed in that command's help. An adoption trial found
//! `check --seeded` in the README but not in the help it read.

use std::collections::BTreeSet;
use std::process::Command;

fn help(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} --help failed");
    String::from_utf8(output.stdout).unwrap()
}

/// The subcommands that `reproit --help` lists.
fn commands() -> BTreeSet<String> {
    let top = help(&[]);
    let listed = top.split("Commands:").nth(1).expect("a command list");
    let listed = listed.split("\n\n").next().unwrap_or_default();
    let names = listed
        .lines()
        .filter_map(|line| line.split_whitespace().next());
    names
        .filter(|name| *name != "help")
        .map(str::to_owned)
        .collect()
}

/// Each command and flag of the README: `reproit <command> ... --flag` up to
/// the end of the code span or a shell comment, and the `init` flags that
/// its Rust section names alone. The replay, `reproit <id>`, is the empty
/// command: its flags are in the top-level help.
fn readme_flags(commands: &BTreeSet<String>) -> BTreeSet<(String, String)> {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));
    let readme = readme.unwrap();
    let call = regex::Regex::new(r"reproit (<id>|[fs]-[0-9][0-9a-z-]*|[a-z]+)([^`#\n]*)").unwrap();
    let flag = regex::Regex::new(r"--[a-z][a-z-]*").unwrap();
    let mut found = BTreeSet::new();
    for line in readme.lines() {
        for called in call.captures_iter(line) {
            let replay = called[1].starts_with('<') || called[1].contains('-');
            if !replay && !commands.contains(&called[1]) {
                continue;
            }
            let command = if replay { "" } else { &called[1] };
            for named in flag.find_iter(&called[2]) {
                found.insert((command.to_owned(), named.as_str().to_owned()));
            }
        }
    }
    for named in ["--dry-run", "--yes"] {
        found.insert(("init".to_owned(), named.to_owned()));
    }
    found
}

#[test]
fn every_readme_flag_is_in_the_help() {
    let commands = commands();
    // The six commands of "Commands", plus `mcp`. The sixth is the bare ID.
    let expected = ["init", "bugs", "keep", "check", "remove", "mcp"];
    let expected: BTreeSet<String> = expected.into_iter().map(str::to_owned).collect();
    assert_eq!(commands, expected);
    let flags = readme_flags(&commands);
    assert!(flags.contains(&("check".to_owned(), "--seeded".to_owned())));
    assert!(flags.contains(&(String::new(), "--answer".to_owned())));
    let top = help(&[]);
    assert!(top.contains("reproit [OPTIONS] <ID>"), "{top}");
    let missing: Vec<_> = flags
        .iter()
        .filter(|(command, flag)| {
            let shown = if command.is_empty() {
                help(&[])
            } else {
                help(&[command])
            };
            !shown.contains(&format!("{flag} "))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "README flags missing from the help: {missing:?}"
    );
}

#[test]
fn every_argument_and_flag_has_a_description() {
    for command in commands() {
        let text = help(&[&command]);
        let listed = text
            .split_once("Arguments:")
            .map_or(text.as_str(), |(_, rest)| rest);
        let bare: Vec<_> = listed
            .lines()
            .filter(|line| line.starts_with("  "))
            .filter(|line| {
                line.split("  ")
                    .filter(|part| !part.trim().is_empty())
                    .count()
                    < 2
            })
            .collect();
        assert!(bare.is_empty(), "{command}: no description for {bare:?}");
    }
}

fn reproit(args: &[&str]) -> std::process::Output {
    let dir = std::env::temp_dir();
    Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

/// Decision 344: `reproit <id>` is no command and no alias. It, a mistyped command,
/// and any other word that is not an ID stop with the list of commands,
/// before the CLI looks for a project.
#[test]
fn a_word_that_is_no_command_and_no_id_is_refused() {
    for args in [
        &["fix"][..],
        &["fix", "f-1796315793721-1a"],
        &["fxi"],
        &["--json", "fix"],
    ] {
        let output = reproit(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let word = if args.contains(&"fxi") { "fxi" } else { "fix" };
        let expected = format!("error: \"{word}\" is not a command or a capture ID");
        assert!(stderr.starts_with(&expected), "{args:?}: {stderr}");
        assert!(
            stderr.contains("init, bugs, keep, check, remove, mcp"),
            "{stderr}"
        );
    }
}

/// A replay flag before a command name is refused with its name, before the
/// CLI looks for a project. `--json` stays a flag of every command.
#[test]
fn a_replay_flag_before_a_command_is_refused() {
    for (args, flag, command) in [
        (
            &["--no-sandbox", "keep", "f-1796315793721-1a"][..],
            "--no-sandbox",
            "keep",
        ),
        (&["--answer", "y", "z.json", "check"], "--answer", "check"),
    ] {
        let output = reproit(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = format!("error: {flag} applies only to `reproit <id>`, not to `{command}`");
        assert!(stderr.starts_with(&expected), "{args:?}: {stderr}");
    }
    let output = reproit(&["--json", "check"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no reproit.toml"), "{stderr}");
}
