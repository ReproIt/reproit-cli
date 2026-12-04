//! `reproit --version` names the build. Trial 15 ran a CLI build that did not
//! match the docs, and the version line did not show it.

use std::process::Command;

fn version(flag: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg(flag)
        .output()
        .unwrap();
    assert!(output.status.success(), "{flag} failed");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn version_names_the_version_and_the_build() {
    let line = version("--version");
    let form = regex::Regex::new(concat!(
        r"^reproit (\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]+)?)",
        r" \(build ([0-9a-f]{12}(?:-dirty)?|unknown)\)\n$",
    ))
    .unwrap();
    let found = form.captures(&line).unwrap_or_else(|| panic!("{line:?}"));
    // The test compiles in the same cargo run as the CLI, so it sees the same
    // environment that build.rs read.
    let expected = option_env!("REPROIT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    assert_eq!(&found[1], expected);
    if let Some(id) = option_env!("REPROIT_BUILD_ID") {
        assert_eq!(&found[2], id);
    }
    assert_eq!(version("-V"), line);
}
