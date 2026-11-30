//! Embeds the git revision, so every capture names the build that made it.
//! `reproit init` writes this file.

use std::process::Command;

// The build script runs at build time, not in the app, so it needs no hook.
#[allow(clippy::disallowed_methods)]
fn main() {
    // A build without git (a container image) passes the revision in.
    let revision = std::env::var("REPROIT_REVISION").unwrap_or_else(|_| {
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    });
    println!("cargo:rerun-if-env-changed=REPROIT_REVISION");
    println!("cargo:rustc-env=REPROIT_REVISION={revision}");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");
}
