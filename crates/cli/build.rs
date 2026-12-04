//! Sets `REPROIT_BUILD_VERSION` and `REPROIT_BUILD_ID` for `reproit --version`,
//! so a user can tell which build of the CLI runs. The npm prebuild copies the
//! source without `.git`, so it gives both values in the environment.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=REPROIT_VERSION");
    println!("cargo:rerun-if-env-changed=REPROIT_BUILD_ID");
    let version = match std::env::var("REPROIT_VERSION") {
        Ok(version) => checked_version(version),
        Err(_) => std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION"),
    };
    let id = match std::env::var("REPROIT_BUILD_ID") {
        Ok(id) => checked_id(id),
        Err(_) => git_id().unwrap_or_else(|| "unknown".to_owned()),
    };
    println!("cargo:rustc-env=REPROIT_BUILD_VERSION={version}");
    println!("cargo:rustc-env=REPROIT_BUILD_ID={id}");
}

/// A version that cannot break the `--version` line. A bad value stops the build.
fn checked_version(version: String) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+');
    assert!(
        !version.is_empty() && version.chars().all(allowed),
        "REPROIT_VERSION must be a semantic version, not {version:?}"
    );
    version
}

/// A build id in the form that `git_id` makes. A bad value stops the build.
fn checked_id(id: String) -> String {
    let commit = id.strip_suffix("-dirty").unwrap_or(&id);
    assert!(
        commit.len() == 12 && commit.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
        "REPROIT_BUILD_ID must be 12 lowercase hex digits and an optional -dirty, not {id:?}"
    );
    id
}

/// The short commit of the source, with `-dirty` when the tree has changes.
/// `None` when there is no git or no repository.
fn git_id() -> Option<String> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let dir = Path::new(&manifest);
    let commit = git(dir, &["rev-parse", "--short=12", "HEAD"])?;
    // A commit, a checkout, or `git add` changes these files. An edit of the
    // workspace sources changes `crates` and the workspace manifests.
    for name in ["HEAD", "index", "packed-refs", "refs"] {
        if let Some(path) = git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        ) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    for name in ["crates", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={root}/{name}");
    }
    let status = git(dir, &["status", "--porcelain"])?;
    let dirty = if status.is_empty() { "" } else { "-dirty" };
    Some(format!("{commit}{dirty}"))
}

/// The trimmed stdout of `git ARGS` in DIR, or `None` when it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}
