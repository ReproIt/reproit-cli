//! Reads kept checks from `reproit/kept/` and raw captures from the sink.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use reproit_engine::journal::sealed_crash;
use reproit_engine::sink::seal::Opener;
use reproit_engine::sink::{Store, subject_key};
use reproit_record::{Capture, DecodeError, decode_capture, encode_capture, newer_format};

use crate::config::Project;
use crate::error::CliError;
use crate::key_file;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Kept(PathBuf),
    Store,
}

/// Finds a capture by ID, or by a unique ID prefix. Kept checks win.
pub fn load(project: &Project, id: &str) -> Result<(Capture, Source), CliError> {
    let path = project.kept_path(id);
    if path.is_file() {
        return Ok((read_file(&path, id)?, Source::Kept(path)));
    }
    let store = project.store()?;
    if let Some((_, bytes)) = stored_key(&store, id)? {
        let plain = Keys::of(project).open(&bytes, id)?;
        return Ok((decode(&plain, id)?, Source::Store));
    }
    let checks = kept(project)?;
    let mut ids: BTreeSet<String> = checks.iter().map(|(_, c)| c.id.to_string()).collect();
    ids.extend(names(&store, CAPTURES)?);
    let matches: Vec<&String> = ids.iter().filter(|c| c.starts_with(id)).collect();
    match matches.as_slice() {
        [only] if only.as_str() != id => load(project, only),
        [] | [_] => Err(not_found(id)),
        many => Err(CliError::capture(
            id,
            format!("prefix matches {} captures", many.len()),
        )),
    }
}

pub fn not_found(id: &str) -> CliError {
    CliError::capture(id, "not found in reproit/kept/ or the sink")
}

pub fn kept(project: &Project) -> Result<Vec<(PathBuf, Capture)>, CliError> {
    let mut checks = Vec::new();
    for path in kept_paths(project)? {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        checks.push((path.clone(), read_file(&path, &id)?));
    }
    checks.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    Ok(checks)
}

pub fn kept_paths(project: &Project) -> Result<Vec<PathBuf>, CliError> {
    let dir = project.kept_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CliError::io(dir.display(), &error)),
    };
    let paths = entries.filter_map(Result::ok).map(|entry| entry.path());
    Ok(paths
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect())
}

/// The sink prefix of raw captures.
pub const CAPTURES: &str = "captures/";

pub fn stored_key(store: &Store, id: &str) -> Result<Option<(String, Vec<u8>)>, CliError> {
    let key = format!("{CAPTURES}{id}.json");
    Ok(store.get(&key)?.map(|bytes| (key, bytes)))
}

pub fn stored(project: &Project) -> Result<Vec<Capture>, CliError> {
    let store = project.store()?;
    let (mut captures, mut keys) = (Vec::new(), Keys::of(project));
    for key in store.list(CAPTURES)? {
        if let Some(bytes) = store.get(&key)? {
            captures.push(decode(&keys.open(&bytes, &key)?, &key)?);
        }
    }
    captures.sort_by_key(|capture| std::cmp::Reverse(capture.captured_at_ms));
    Ok(captures)
}

/// Opens sealed captures with the keys of `[sink] public_key` (`key_file`). It
/// reads them at the first capture, so a command that finds no capture needs none.
pub struct Keys(pub Option<Opener>, pub Option<String>);

impl Keys {
    pub fn of(project: &Project) -> Keys {
        let sink = project.config.sink.as_ref();
        Keys(None, sink.and_then(|sink| sink.public_key.clone()))
    }

    pub fn open(&mut self, sealed: &[u8], id: &str) -> Result<Vec<u8>, CliError> {
        let opener = match &mut self.0 {
            Some(opener) => opener,
            empty => empty.insert(key_file::opener(self.1.as_deref())?),
        };
        let plain = (opener.open(sealed)).map_err(|error| CliError::capture(id, error))?;
        // The crash of a process whose journal key was gone comes as its
        // sealed records (decision 176). Each reader gets the capture.
        match sealed_crash::open(&plain, opener) {
            Ok(None) => Ok(plain),
            Ok(Some(capture)) => encode_capture(&capture).map_err(|e| CliError::capture(id, e)),
            Err(error) => Err(CliError::capture(id, error)),
        }
    }
}

/// Deletes a raw capture and the subject index objects that name it. `bytes`
/// is the opened capture, because the sealed one hides its subjects.
pub fn delete_capture(store: &Store, key: &str, bytes: &[u8]) -> Result<(), CliError> {
    match decode_capture(bytes) {
        Ok(capture) => {
            for subject in &capture.subjects {
                store.delete(&subject_key(subject, capture.id.as_str()))?;
            }
        }
        // A newer capture can hold subjects that this build cannot find.
        Err(DecodeError::Newer { found }) => {
            let id = key
                .strip_prefix(CAPTURES)
                .and_then(|k| k.strip_suffix(".json"));
            return Err(newer(id.unwrap_or(key), found));
        }
        Err(_) => {}
    }
    Ok(store.delete(key)?)
}

pub fn write_kept(project: &Project, capture: &Capture) -> Result<PathBuf, CliError> {
    let bytes = encode_capture(capture).map_err(|e| CliError::capture(&capture.id, e))?;
    let path = project.kept_path(capture.id.as_str());
    let dir = project.kept_dir();
    std::fs::create_dir_all(&dir).map_err(|e| CliError::io(dir.display(), &e))?;
    let partial = path.with_extension("partial");
    // Kept checks are reviewed in pull requests, so they are stored indented.
    let value = serde_json::from_slice::<serde_json::Value>(&bytes);
    let pretty = value.and_then(|value| serde_json::to_vec_pretty(&value));
    let pretty = pretty.map_or_else(|_| bytes.clone(), |b| [b, b"\n".to_vec()].concat());
    std::fs::write(&partial, pretty).map_err(|e| CliError::io(partial.display(), &e))?;
    std::fs::rename(&partial, &path).map_err(|e| CliError::io(path.display(), &e))?;
    Ok(path)
}

fn names(store: &Store, prefix: &str) -> Result<Vec<String>, CliError> {
    let name = |key: String| Some(key.strip_prefix(prefix)?.strip_suffix(".json")?.to_owned());
    Ok(store.list(prefix)?.into_iter().filter_map(name).collect())
}

fn read_file(path: &Path, id: &str) -> Result<Capture, CliError> {
    let bytes = std::fs::read(path).map_err(|e| CliError::io(path.display(), &e))?;
    decode(&bytes, id)
}

fn decode(bytes: &[u8], id: &str) -> Result<Capture, CliError> {
    decode_capture(bytes).map_err(|error| match error {
        DecodeError::Newer { found } => newer(id, found),
        error => CliError::capture(id, error),
    })
}

fn newer(id: &str, found: u64) -> CliError {
    CliError::Usage(newer_format(&format!("capture {id}"), found))
}
