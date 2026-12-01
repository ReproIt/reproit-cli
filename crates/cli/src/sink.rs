//! Reads captures: kept checks from `reproit/kept/`, and raw captures from
//! the configured sink or `.reproit/`. A raw capture is under `captures/`,
//! or under `triaged/` when a triage item references it, because the bucket
//! lifecycle rule expires only `captures/` (see `prune`).

use std::path::{Path, PathBuf};

use reproit_engine::sink::Store;
use reproit_record::{Capture, decode_capture, encode_capture};

use crate::config::Project;
use crate::error::CliError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Kept(PathBuf),
    Store,
}

/// Finds a capture by ID, or by a unique ID prefix. Kept checks win.
pub fn load(project: &Project, id: &str) -> Result<(Capture, Source), CliError> {
    let kept = project.kept_path(id);
    if kept.is_file() {
        return Ok((read_file(&kept, id)?, Source::Kept(kept)));
    }
    if let Some((_, bytes)) = stored_key(&project.store()?, id)? {
        return Ok((decode(&bytes, id)?, Source::Store));
    }
    let ids = all_ids(project)?;
    let matches: Vec<&String> = ids.iter().filter(|c| c.starts_with(id)).collect();
    let count = matches.len();
    match matches.as_slice() {
        [only] if only.as_str() != id => load(project, only),
        [] | [_] => Err(not_found(id)),
        _ => Err(CliError::capture(
            id,
            format!("prefix matches {count} captures"),
        )),
    }
}

pub fn not_found(id: &str) -> CliError {
    CliError::capture(id, "not found in reproit/kept/ or the sink")
}

pub fn kept(project: &Project) -> Result<Vec<(PathBuf, Capture)>, CliError> {
    let dir = project.kept_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CliError::io(dir.display(), &error)),
    };
    let mut checks = Vec::new();
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if path.extension().is_some_and(|ext| ext == "json") {
            let id = path.file_stem().unwrap_or_default().to_string_lossy();
            checks.push((path.clone(), read_file(&path, &id)?));
        }
    }
    checks.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    Ok(checks)
}

/// Where raw captures are stored.
pub const PREFIXES: [&str; 2] = ["captures/", "triaged/"];

/// The key and bytes of a raw capture.
pub fn stored_key(store: &Store, id: &str) -> Result<Option<(String, Vec<u8>)>, CliError> {
    for prefix in PREFIXES {
        let key = format!("{prefix}{id}.json");
        if let Some(bytes) = store.get(&key)? {
            return Ok(Some((key, bytes)));
        }
    }
    Ok(None)
}

pub fn stored(project: &Project) -> Result<Vec<Capture>, CliError> {
    let store = project.store()?;
    let mut captures = Vec::new();
    for prefix in PREFIXES {
        for key in store.list(prefix)? {
            if let Some(bytes) = store.get(&key)? {
                captures.push(decode(&bytes, &key)?);
            }
        }
    }
    captures.sort_by_key(|capture| std::cmp::Reverse(capture.captured_at_ms));
    Ok(captures)
}

/// Writes a kept check atomically.
pub fn write_kept(project: &Project, capture: &Capture) -> Result<PathBuf, CliError> {
    let bytes = encode_capture(capture).map_err(|e| CliError::capture(&capture.id, e))?;
    let path = project.kept_path(capture.id.as_str());
    let dir = project.kept_dir();
    std::fs::create_dir_all(&dir).map_err(|e| CliError::io(dir.display(), &e))?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, pretty_json(&bytes))
        .map_err(|e| CliError::io(partial.display(), &e))?;
    std::fs::rename(&partial, &path).map_err(|e| CliError::io(path.display(), &e))?;
    Ok(path)
}

/// Kept checks are reviewed in pull requests, so they are stored indented.
fn pretty_json(canonical: &[u8]) -> Vec<u8> {
    let value = serde_json::from_slice::<serde_json::Value>(canonical);
    let pretty = value.and_then(|value| serde_json::to_vec_pretty(&value));
    pretty.map_or_else(
        |_| canonical.to_vec(),
        |bytes| [bytes, b"\n".to_vec()].concat(),
    )
}

/// The names of the `.json` objects under `prefix`.
pub fn names(store: &Store, prefix: &str) -> Result<Vec<String>, CliError> {
    let name = |key: String| Some(key.strip_prefix(prefix)?.strip_suffix(".json")?.to_owned());
    Ok(store.list(prefix)?.into_iter().filter_map(name).collect())
}

fn all_ids(project: &Project) -> Result<Vec<String>, CliError> {
    let store = project.store()?;
    let mut ids = Vec::new();
    for prefix in PREFIXES {
        ids.extend(names(&store, prefix)?);
    }
    let kept = kept(project)?;
    ids.extend(kept.iter().map(|(_, capture)| capture.id.to_string()));
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn read_file(path: &Path, id: &str) -> Result<Capture, CliError> {
    let bytes = std::fs::read(path).map_err(|e| CliError::io(path.display(), &e))?;
    decode(&bytes, id)
}

fn decode(bytes: &[u8], id: &str) -> Result<Capture, CliError> {
    decode_capture(bytes).map_err(|e| CliError::capture(id, e))
}
