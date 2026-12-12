//! A `docker` stand-in for the CLI tests, as an executable because Windows
//! runs no script as `docker`. It appends each command line to the file that
//! `REPROIT_TEST_DOCKER_CALLS` names, answers `version`, lists no container
//! for `ps`, and refuses every other command.

use std::io::Write as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(path) = std::env::var_os("REPROIT_TEST_DOCKER_CALLS") {
        let mut options = std::fs::OpenOptions::new();
        let mut calls = options
            .create(true)
            .append(true)
            .open(path)
            .expect("calls file");
        writeln!(calls, "{}", args.join(" ")).expect("calls file");
    }
    match args.first().map(String::as_str) {
        Some("version") => {
            println!("29.0");
            ExitCode::SUCCESS
        }
        Some("ps") => ExitCode::SUCCESS,
        _ => {
            eprintln!("refused");
            ExitCode::FAILURE
        }
    }
}
