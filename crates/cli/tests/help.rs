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
/// its Rust section names alone.
fn readme_flags(commands: &BTreeSet<String>) -> BTreeSet<(String, String)> {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));
    let readme = readme.unwrap();
    let call = regex::Regex::new(r"reproit ([a-z]+)([^`#\n]*)").unwrap();
    let flag = regex::Regex::new(r"--[a-z][a-z-]*").unwrap();
    let mut found = BTreeSet::new();
    for line in readme.lines() {
        for called in call.captures_iter(line) {
            if !commands.contains(&called[1]) {
                continue;
            }
            for named in flag.find_iter(&called[2]) {
                found.insert((called[1].to_owned(), named.as_str().to_owned()));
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
    // The six commands of "Simple product", plus `run` and `mcp`.
    let expected = [
        "init", "bugs", "fix", "keep", "check", "remove", "run", "mcp",
    ];
    let expected: BTreeSet<String> = expected.into_iter().map(str::to_owned).collect();
    assert_eq!(commands, expected);
    let flags = readme_flags(&commands);
    assert!(flags.contains(&("check".to_owned(), "--seeded".to_owned())));
    let missing: Vec<_> = flags
        .iter()
        .filter(|(command, flag)| !help(&[command]).contains(&format!("{flag} ")))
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
