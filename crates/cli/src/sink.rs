//! Reads kept checks from `reproit/kept/` and raw captures from the sink.
//! One object that cannot be read never stops a command that reads the
//! others: each reader gets it as `Unreadable` (decision 302).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use reproit_engine::journal::sealed_crash;
use reproit_engine::sink::seal::Opener;
use reproit_engine::sink::{Store, subject_key};
use reproit_record::{Capture, DecodeError, decode_capture, encode_capture, newer_format};
use serde::Serialize;

use crate::config::Project;
use crate::error::CliError;
use crate::key_file;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Kept(PathBuf),
    Store,
}

/// A capture or a kept check that this CLI cannot read: JSON that is not
/// valid, a format it does not know, a capture that validation refuses, or
/// a seal that the private key does not open.
#[derive(Clone, Debug, Serialize)]
pub struct Unreadable {
    pub id: String,
    pub reason: String,
    pub kept: bool,
}

impl Unreadable {
    /// One line with the reason and the command that deletes it. A reason
    /// can quote capture data, so it is masked (decision 241).
    pub fn line(&self) -> String {
        let (what, id) = (if self.kept { "kept check" } else { "capture" }, &self.id);
        let reason = crate::commands::masked(self.reason.trim_end_matches('.'));
        let why = if self.kept { " --reason <why>" } else { "" };
        let remove = format!("reproit remove {id}{why}");
        format!("{what} {id} cannot be read: {reason}. To delete it, run `{remove}`")
    }

    pub fn error(&self) -> CliError {
        CliError::Usage(self.line())
    }
}

/// A capture, or why the object of the ID cannot be read.
pub type Read = Result<(Capture, Source), Unreadable>;

/// Finds a capture by ID, or by a unique ID prefix. Kept checks win.
pub fn load(project: &Project, id: &str) -> Result<(Capture, Source), CliError> {
    find(project, id)?.map_err(|unreadable| unreadable.error())
}

/// As `load`, with an object that cannot be read as `Err` inside.
pub fn find(project: &Project, id: &str) -> Result<Read, CliError> {
    let path = project.kept_path(id);
    if path.is_file() {
        return Ok(read_file(&path, id).map(|capture| (capture, Source::Kept(path))));
    }
    let store = project.store()?;
    if let Some((_, bytes)) = stored_key(&store, id)? {
        let read = Keys::of(project).read(&bytes, id)?;
        return Ok(read.map(|capture| (capture, Source::Store)));
    }
    let stem = |path: &PathBuf| Some(path.file_stem()?.to_string_lossy().into_owned());
    let mut ids: BTreeSet<String> = kept_paths(project)?.iter().filter_map(stem).collect();
    let stored = store.list(CAPTURES)?;
    ids.extend(stored.iter().filter_map(|key| Some(id_of(key)?.to_owned())));
    let matches: Vec<&String> = ids.iter().filter(|c| c.starts_with(id)).collect();
    let many = format!("prefix matches {} captures", matches.len());
    match matches.as_slice() {
        [only] if only.as_str() != id => find(project, only),
        [] | [_] => Err(not_found(id)),
        _ => Err(CliError::capture(id, many)),
    }
}

/// The values that can be read, and the objects that cannot.
pub fn split<T>(reads: impl IntoIterator<Item = Result<T, Unreadable>>) -> Split<T> {
    let (read, unreadable): (Vec<_>, Vec<_>) = reads.into_iter().partition(Result::is_ok);
    let unreadable = unreadable.into_iter().filter_map(Result::err).collect();
    (read.into_iter().flatten().collect(), unreadable)
}

/// What can be read, and what cannot.
pub type Split<T> = (Vec<T>, Vec<Unreadable>);

pub fn not_found(id: &str) -> CliError {
    CliError::capture(id, "not found in reproit/kept/ or the sink")
}

/// The kept checks that can be read, by ID, and those that cannot.
pub type Kept = Split<(PathBuf, Capture)>;

pub fn kept(project: &Project) -> Result<Kept, CliError> {
    let read = |path: PathBuf| {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        read_file(&path, &id).map(|capture| (path.clone(), capture))
    };
    let (mut checks, mut unreadable) = split(kept_paths(project)?.into_iter().map(read));
    checks.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    unreadable.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((checks, unreadable))
}

pub fn kept_paths(project: &Project) -> Result<Vec<PathBuf>, CliError> {
    let dir = project.kept_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CliError::io(dir.display(), &error)),
    };
    let paths = entries.filter_map(Result::ok).map(|entry| entry.path());
    let json = |path: &PathBuf| path.extension().is_some_and(|ext| ext == "json");
    Ok(paths.filter(json).collect())
}

/// The sink prefix of raw captures.
pub const CAPTURES: &str = "captures/";

pub fn stored_key(store: &Store, id: &str) -> Result<Option<(String, Vec<u8>)>, CliError> {
    let key = format!("{CAPTURES}{id}.json");
    Ok(store.get(&key)?.map(|bytes| (key, bytes)))
}

/// The raw captures in the sink, newest first, and the objects that cannot
/// be read.
pub type Stored = Split<Capture>;

pub fn stored(project: &Project) -> Result<Stored, CliError> {
    let (store, mut keys, mut reads) = (project.store()?, Keys::of(project), Vec::new());
    for key in store.list(CAPTURES)? {
        if let Some(bytes) = store.get(&key)? {
            reads.push(keys.read(&bytes, id_of(&key).unwrap_or(&key))?);
        }
    }
    let (mut captures, unreadable) = split(reads);
    captures.sort_by_key(|capture| std::cmp::Reverse(capture.captured_at_ms));
    Ok((captures, unreadable))
}

/// Opens sealed captures with the keys of `[sink] public_key` (`key_file`). It
/// reads them at the first capture, so a command that finds no capture needs none.
pub struct Keys(pub Option<Opener>, pub Option<String>);

impl Keys {
    pub fn of(project: &Project) -> Keys {
        let sink = project.config.sink.as_ref();
        Keys(None, sink.and_then(|sink| sink.public_key.clone()))
    }

    /// No private key is an error of the setup, and stops the command.
    fn opener(&mut self) -> Result<&Opener, CliError> {
        Ok(match &mut self.0 {
            Some(opener) => opener,
            empty => empty.insert(key_file::opener(self.1.as_deref())?),
        })
    }

    /// The capture in the sealed sink object `id`, or why it cannot be read.
    pub fn read(
        &mut self,
        sealed: &[u8],
        id: &str,
    ) -> Result<Result<Capture, Unreadable>, CliError> {
        let opener = self.opener()?;
        let capture = opened(opener, sealed).and_then(|plain| decode(&plain));
        Ok(capture.map_err(|reason| Unreadable {
            id: id.to_owned(),
            reason,
            kept: false,
        }))
    }

    /// The subjects of a sealed sink object, from its top level, with no
    /// other check: a capture and a sealed crash object both hold them there.
    /// None when the object cannot be opened or holds no list.
    fn subjects(&mut self, sealed: &[u8]) -> Result<Vec<String>, CliError> {
        #[derive(serde::Deserialize)]
        struct Top {
            subjects: Vec<String>,
        }
        let plain = self.opener()?.open(sealed).unwrap_or_default();
        let top = serde_json::from_slice::<Top>(&plain).map_or_else(|_| Vec::new(), |t| t.subjects);
        // A subject becomes an object key, so only the shape a capture allows counts.
        let hex =
            |s: &String| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        Ok(top.into_iter().filter(hex).collect())
    }
}

/// The plain capture in a sealed sink object. The crash of a process whose
/// journal key was gone comes as its sealed records (decision 176), and
/// each reader gets the capture.
fn opened(opener: &Opener, sealed: &[u8]) -> Result<Vec<u8>, String> {
    let plain = opener.open(sealed).map_err(|error| error.to_string())?;
    match sealed_crash::open(&plain, opener)? {
        None => Ok(plain),
        Some(capture) => encode_capture(&capture).map_err(|error| error.to_string()),
    }
}

/// Deletes a raw capture by its key, whether it can be read or not, and the
/// subject index objects that it names. The seal hides the subjects, so
/// `keys` opens it. An index object left without its capture is harmless.
pub fn delete_capture(
    store: &Store,
    keys: &mut Keys,
    key: &str,
    sealed: &[u8],
) -> Result<(), CliError> {
    let id = id_of(key).unwrap_or(key);
    for subject in keys.subjects(sealed)? {
        store.delete(&subject_key(&subject, id))?;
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

/// The capture ID in a sink key of `CAPTURES`.
fn id_of(key: &str) -> Option<&str> {
    key.strip_prefix(CAPTURES)?.strip_suffix(".json")
}

fn read_file(path: &Path, id: &str) -> Result<Capture, Unreadable> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string());
    bytes
        .and_then(|bytes| decode(&bytes))
        .map_err(|reason| Unreadable {
            id: id.to_owned(),
            reason,
            kept: true,
        })
}

fn decode(bytes: &[u8]) -> Result<Capture, String> {
    decode_capture(bytes).map_err(|error| match error {
        DecodeError::Newer { found } => newer_format("it", found),
        error => error.to_string(),
    })
}
