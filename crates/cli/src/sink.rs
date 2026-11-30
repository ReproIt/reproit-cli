//! Reads captures: kept checks from `reproit/kept/`, and raw captures from
//! the configured sink or `.reproit/captures/`.

use std::path::PathBuf;

use reproit_record::{Capture, decode_capture, encode_capture};

use crate::config::Project;
use crate::error::CliError;

/// Where a capture was found.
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
    let store = project.store()?;
    let key = format!("captures/{id}.json");
    if let Some(bytes) = store.get(&key).map_err(|e| CliError::Sink(e.to_string()))? {
        return Ok((decode(&bytes, id)?, Source::Store));
    }
    let matches: Vec<String> = all_ids(project)?
        .into_iter()
        .filter(|candidate| candidate.starts_with(id))
        .collect();
    match matches.as_slice() {
        [only] if only != id => load(project, only),
        [] | [_] => Err(CliError::Capture {
            id: id.to_owned(),
            reason: "not found in reproit/kept/ or the sink".into(),
        }),
        many => Err(CliError::Capture {
            id: id.to_owned(),
            reason: format!("prefix matches {} captures", many.len()),
        }),
    }
}

/// Every kept check, sorted by ID.
pub fn kept(project: &Project) -> Result<Vec<(PathBuf, Capture)>, CliError> {
    let dir = project.kept_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CliError::io(&dir.display().to_string(), &error)),
    };
    let mut checks = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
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

/// Every raw capture in the sink.
pub fn stored(project: &Project) -> Result<Vec<Capture>, CliError> {
    let store = project.store()?;
    let keys = store
        .list("captures/")
        .map_err(|e| CliError::Sink(e.to_string()))?;
    let mut captures = Vec::new();
    for key in keys {
        if let Some(bytes) = store.get(&key).map_err(|e| CliError::Sink(e.to_string()))? {
            captures.push(decode(&bytes, &key)?);
        }
    }
    captures.sort_by_key(|capture| std::cmp::Reverse(capture.captured_at_ms));
    Ok(captures)
}

/// Writes a kept check atomically.
pub fn write_kept(project: &Project, capture: &Capture) -> Result<PathBuf, CliError> {
    let bytes = encode_capture(capture).map_err(|e| CliError::Capture {
        id: capture.id.to_string(),
        reason: e.to_string(),
    })?;
    let path = project.kept_path(capture.id.as_str());
    let dir = project.kept_dir();
    std::fs::create_dir_all(&dir).map_err(|e| CliError::io(&dir.display().to_string(), &e))?;
    let partial = path.with_extension("partial");
    let pretty = pretty_json(&bytes);
    std::fs::write(&partial, pretty)
        .map_err(|e| CliError::io(&partial.display().to_string(), &e))?;
    std::fs::rename(&partial, &path).map_err(|e| CliError::io(&path.display().to_string(), &e))?;
    Ok(path)
}

/// Kept checks are reviewed in pull requests, so they are stored indented.
fn pretty_json(canonical: &[u8]) -> Vec<u8> {
    serde_json::from_slice::<serde_json::Value>(canonical)
        .and_then(|value| serde_json::to_vec_pretty(&value))
        .map_or_else(
            |_| canonical.to_vec(),
            |mut bytes| {
                bytes.push(b'\n');
                bytes
            },
        )
}

fn all_ids(project: &Project) -> Result<Vec<String>, CliError> {
    let store = project.store()?;
    let mut ids: Vec<String> = store
        .list("captures/")
        .map_err(|e| CliError::Sink(e.to_string()))?
        .into_iter()
        .filter_map(|key| {
            key.strip_prefix("captures/")?
                .strip_suffix(".json")
                .map(str::to_owned)
        })
        .collect();
    ids.extend(
        kept(project)?
            .into_iter()
            .map(|(_, capture)| capture.id.to_string()),
    );
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn read_file(path: &std::path::Path, id: &str) -> Result<Capture, CliError> {
    let bytes = std::fs::read(path).map_err(|e| CliError::io(&path.display().to_string(), &e))?;
    decode(&bytes, id)
}

fn decode(bytes: &[u8], id: &str) -> Result<Capture, CliError> {
    decode_capture(bytes).map_err(|e| CliError::Capture {
        id: id.to_owned(),
        reason: e.to_string(),
    })
}
