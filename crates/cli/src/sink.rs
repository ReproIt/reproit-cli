//! Reads captures: kept checks from `reproit/kept/`, and raw captures from
//! the configured sink or `.reproit/captures/`.

use std::path::{Path, PathBuf};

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
    if let Some(bytes) = project.store()?.get(&format!("captures/{id}.json"))? {
        return Ok((decode(&bytes, id)?, Source::Store));
    }
    let matches: Vec<String> = all_ids(project)?
        .into_iter()
        .filter(|candidate| candidate.starts_with(id))
        .collect();
    match matches.as_slice() {
        [only] if only != id => load(project, only),
        [] | [_] => Err(CliError::capture(
            id,
            "not found in reproit/kept/ or the sink",
        )),
        many => Err(CliError::capture(
            id,
            format!("prefix matches {} captures", many.len()),
        )),
    }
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
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            checks.push((path.clone(), read_file(&path, &id)?));
        }
    }
    checks.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    Ok(checks)
}

pub fn stored(project: &Project) -> Result<Vec<Capture>, CliError> {
    let store = project.store()?;
    let mut captures = Vec::new();
    for key in store.list("captures/")? {
        if let Some(bytes) = store.get(&key)? {
            captures.push(decode(&bytes, &key)?);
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
    serde_json::from_slice::<serde_json::Value>(canonical)
        .and_then(|value| serde_json::to_vec_pretty(&value))
        .map_or_else(
            |_| canonical.to_vec(),
            |bytes| [bytes, b"\n".to_vec()].concat(),
        )
}

fn all_ids(project: &Project) -> Result<Vec<String>, CliError> {
    let stored = project
        .store()?
        .list("captures/")?
        .into_iter()
        .filter_map(|key| {
            Some(
                key.strip_prefix("captures/")?
                    .strip_suffix(".json")?
                    .to_owned(),
            )
        });
    let mut ids: Vec<String> = stored.collect();
    ids.extend(
        kept(project)?
            .into_iter()
            .map(|(_, capture)| capture.id.to_string()),
    );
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
