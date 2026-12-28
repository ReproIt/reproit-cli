//! The exported file: JSON with no encryption, which anyone can read, replay, and share.
//!
//! The file can come from a stranger. So replay takes only recorded calls, clocks, and values from
//! it. The app command and every variable of the app come from this machine.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use reproit_record::{Capture, Limits, Protocol};
use serde::{Deserialize, Serialize};

/// The version of the envelope, not of the capture in it.
const VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 16 << 20;
/// The start of a capture that is sealed with a key.
const SEALED: &[u8] = b"RPIT";

#[derive(Serialize, Deserialize)]
struct Exported {
    reproit_export: u32,
    portable: bool,
    scrubbed: bool,
    capture: Capture,
}

/// The marks alone, so that another JSON file gets a clear message.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Marks {
    reproit_export: u32,
    portable: bool,
    scrubbed: bool,
}

/// The protocols that export can make safe.
pub const PROTOCOLS: [Protocol; 4] =
    [Protocol::Http, Protocol::Postgres, Protocol::Mysql, Protocol::Redis];

/// Removes everything that could reach the environment of the app: the variables that it read, the
/// names of its backends, its timezone, and its hash seed.
pub fn without_env(capture: &mut Capture) {
    capture.ticks.env.clear();
    capture.backend_env = None;
    capture.timezone = None;
    capture.python_hash_seed = None;
}

/// The ends of the names of exported files. A GitHub issue accepts no `.cap` attachment, so a
/// reporter adds `.txt` or `.json`, and the file then works as it comes from the issue.
const NAME_ENDS: [&str; 3] = [".cap", ".cap.txt", ".cap.json"];

/// True for an argument that names a file and not a capture ID.
#[must_use]
pub fn is_path(text: &str) -> bool {
    let name = text.to_ascii_lowercase();
    NAME_ENDS.iter().any(|end| name.ends_with(end))
}

/// Reads an exported file. Nothing in it reaches the environment of the app, also when someone
/// edited it.
///
/// # Errors
/// The file cannot be read, is sealed, is not marked as portable, or holds no valid capture.
pub fn read(path: &Path) -> Result<Capture> {
    let shown = path.display();
    let file = std::fs::File::open(path).with_context(|| format!("cannot read {shown}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {shown}"))?;
    ensure!(bytes.len() as u64 <= MAX_FILE_BYTES, "{shown} is over {MAX_FILE_BYTES} bytes");
    if bytes.starts_with(SEALED) {
        bail!(
            "{shown} is sealed with the key of its project. Use its ID there, or make a file to \
             share with `reproit export <id>`"
        );
    }
    let marks: Marks = serde_json::from_slice(&bytes)
        .with_context(|| format!("{shown} is not a file from `reproit export`"))?;
    ensure!(
        marks.portable && marks.scrubbed,
        "{shown} is not marked `portable` and `scrubbed`, so it can hold private data. Make a \
         file to share with `reproit export <id>`"
    );
    ensure!(
        marks.reproit_export == VERSION,
        "{shown} has export version {}, and this reproit reads version {VERSION}",
        marks.reproit_export
    );
    let exported: Exported = serde_json::from_slice(&bytes)
        .with_context(|| format!("{shown} holds no valid capture"))?;
    let mut capture = exported.capture;
    without_env(&mut capture);
    // Export writes no other protocol, and the URL of some names a database from the file.
    let mut calls = capture.support.iter().chain(&capture.boot).chain(&capture.effects);
    let known = calls.all(|effect| PROTOCOLS.contains(&effect.call.protocol()));
    ensure!(known, "{shown} has a call of a protocol that no export holds");
    capture.validate(Limits::DEFAULT).with_context(|| format!("{shown} holds no valid capture"))?;
    Ok(capture)
}

/// The bytes of the exported file for a scrubbed `capture`.
///
/// # Errors
/// The capture is not valid.
pub fn encode(mut capture: Capture) -> Result<Vec<u8>> {
    without_env(&mut capture);
    capture.validate(Limits::DEFAULT)?;
    let exported = Exported { reproit_export: VERSION, portable: true, scrubbed: true, capture };
    let mut bytes = serde_json::to_vec_pretty(&exported)?;
    bytes.push(b'\n');
    ensure!(bytes.len() as u64 <= MAX_FILE_BYTES, "the export is over {MAX_FILE_BYTES} bytes");
    Ok(bytes)
}

/// Writes the file. It replaces an earlier export, and nothing else.
///
/// # Errors
/// `path` is another file, or it cannot be written.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        read(path).context("the output file exists and is no export, so it stays as it is")?;
    }
    std::fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))
}
