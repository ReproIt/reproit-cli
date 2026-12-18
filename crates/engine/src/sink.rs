//! Where sealed captures live: a local directory, an S3-compatible bucket, or Repro It Cloud.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use reproit_record::TraceId;

use crate::{CloudSink, EngineError, S3Sink};

/// A dot file in the sink folder that asks every service on this folder to flush a trace. It
/// starts with a dot, so `check_name` and `list` never show it.
const FLUSH_PREFIX: &str = ".flush-";
/// How long a flush marker stays. A watcher polls in well under a second.
const FLUSH_TTL: std::time::Duration = std::time::Duration::from_secs(60);
/// The most trace IDs that one marker scan or Cloud flush reply gives.
pub(crate) const MAX_FLUSHES: usize = 1_000;

/// Object names are plain file names so that no name can leave the directory or prefix.
pub(crate) fn check_name(name: &str) -> Result<(), EngineError> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(EngineError::InvalidName(name.to_owned())) }
}

/// A valid object name with the extension `ext`. Dot-named temp files never match.
fn has_ext(name: &str, ext: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| e == ext) && check_name(name).is_ok()
}

pub enum Sink {
    Local { dir: PathBuf },
    S3(S3Sink),
    Cloud(CloudSink),
}

/// Eight random bytes in hex, to make a private file name.
fn random_tag() -> String {
    let mut tag = [0u8; 8];
    crate::os_random(&mut tag);
    hex::encode(tag)
}

/// Writes `dir/name` atomically: readers see the old object or the new one.
pub(crate) async fn write_atomic(
    dir: &PathBuf,
    name: &str,
    bytes: &[u8],
) -> Result<(), EngineError> {
    check_name(name)?;
    tokio::fs::create_dir_all(dir).await?;
    let temp = dir.join(format!(".{name}.{}.tmp", random_tag()));
    tokio::fs::write(&temp, bytes).await?;
    if let Err(err) = tokio::fs::rename(&temp, dir.join(name)).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(err.into());
    }
    Ok(())
}

impl Sink {
    /// Writes an object. A local write is atomic: readers see the old object or the new one.
    ///
    /// # Errors
    /// The name is not a plain file name, or the write failed.
    pub async fn put(&self, name: &str, bytes: Vec<u8>) -> Result<(), EngineError> {
        check_name(name)?;
        match self {
            Self::Local { dir } => write_atomic(dir, name, &bytes).await,
            Self::S3(s3) => s3.put(name, bytes).await,
            Self::Cloud(cloud) => cloud.put(name, &bytes).await,
        }
    }

    /// # Errors
    /// The name is not valid, the object does not exist, or the read failed.
    pub async fn get(&self, name: &str) -> Result<Vec<u8>, EngineError> {
        check_name(name)?;
        match self {
            Self::Local { dir } => local(name, tokio::fs::read(dir.join(name)).await),
            Self::S3(s3) => s3.get(name).await,
            Self::Cloud(cloud) => cloud.get(name).await,
        }
    }

    /// The names of all objects with the extension `ext`, for example `cap`, sorted.
    ///
    /// # Errors
    /// The listing failed. A local directory that does not exist lists as empty.
    pub async fn list(&self, ext: &str) -> Result<Vec<String>, EngineError> {
        let mut names = match self {
            Self::Local { dir } => list_dir(dir).await?,
            Self::S3(s3) => s3.list().await?,
            Self::Cloud(cloud) => cloud.list(ext).await?,
        };
        names.retain(|n| has_ext(n, ext));
        names.sort();
        Ok(names)
    }

    /// # Errors
    /// The name is not valid, or the delete failed.
    pub async fn delete(&self, name: &str) -> Result<(), EngineError> {
        check_name(name)?;
        match self {
            Self::Local { dir } => local(name, tokio::fs::remove_file(dir.join(name)).await),
            Self::S3(s3) => s3.delete(name).await,
            Self::Cloud(cloud) => cloud.delete(name).await,
        }
    }
}

/// A local file result, with a missing file as [`EngineError::NotFound`].
pub(crate) fn local<T>(name: &str, result: std::io::Result<T>) -> Result<T, EngineError> {
    result.map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => EngineError::NotFound(name.to_owned()),
        _ => err.into(),
    })
}

pub(crate) async fn list_dir(dir: &Path) -> Result<Vec<String>, EngineError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Deletes the oldest files of `dir` down to `max_bytes`, never `keep`. Adds each file this call
/// removed to `evicted`, as it goes. A file that another process removed first is not counted,
/// and a failure part way still counts the files already gone.
pub(crate) async fn prune(
    dir: &Path,
    keep: &str,
    max_bytes: u64,
    evicted: &AtomicU64,
) -> Result<(), EngineError> {
    // A sink path that is the kept checks folder must never lose a file to the quota. A
    // `checks/` folder inside the sink is safe, since only files at the top level are pruned.
    if dir.ends_with("checks") {
        return Ok(());
    }
    let (mut total, mut old) = (0u64, Vec::new());
    // Only captures count, so other files in a custom sink path stay. Temp files of writes in
    // flight start with a dot, so `check_name` skips them. Another process can delete a file
    // at any time, so a missing file is skipped.
    let caps = list_dir(dir).await?.into_iter().filter(|n| has_ext(n, "cap"));
    for name in caps {
        let Ok(meta) = tokio::fs::metadata(dir.join(&name)).await else { continue };
        if meta.is_file() {
            total += meta.len();
            if name != keep {
                old.push((meta.modified()?, name, meta.len()));
            }
        }
    }
    old.sort();
    for (_, name, len) in old {
        if total <= max_bytes {
            break;
        }
        if claim_and_remove(dir, &name).await? {
            evicted.fetch_add(1, Ordering::Relaxed);
        }
        total -= len;
    }
    Ok(())
}

/// Removes `dir/name` and returns whether this call was the one that removed it. Concurrent
/// `unlink` calls on one path can all report success on some file systems, so the file is first
/// renamed to a private name. A rename has exactly one winner. A dot name is never listed.
async fn claim_and_remove(dir: &Path, name: &str) -> std::io::Result<bool> {
    let claimed = dir.join(format!(".{name}.{}.evict", random_tag()));
    match tokio::fs::rename(dir.join(name), &claimed).await {
        Ok(()) => tokio::fs::remove_file(&claimed).await.map(|()| true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Asks the services that share `dir` to flush `trace`, and prunes the markers past their TTL.
/// The marker is empty, so a plain write is enough and no reader can see a torn file.
pub(crate) async fn signal_flush(dir: &Path, trace: &TraceId) -> Result<(), EngineError> {
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::write(dir.join(format!("{FLUSH_PREFIX}{trace}")), b"").await?;
    for (name, age) in flush_markers(dir).await? {
        if age >= FLUSH_TTL {
            // Another process may prune it first.
            let _ = tokio::fs::remove_file(dir.join(name)).await;
        }
    }
    Ok(())
}

/// The trace IDs of the live flush markers in `dir`.
pub(crate) async fn flush_signals(dir: &Path) -> Result<Vec<TraceId>, EngineError> {
    let markers = flush_markers(dir).await?;
    let live = markers.into_iter().filter(|(_, age)| *age < FLUSH_TTL);
    let ids = live.filter_map(|(name, _)| name.strip_prefix(FLUSH_PREFIX).map(str::to_owned));
    Ok(ids.filter_map(|id| TraceId::try_from(id).ok()).take(MAX_FLUSHES).collect())
}

/// The marker file names of `dir` with their age.
async fn flush_markers(dir: &Path) -> Result<Vec<(String, std::time::Duration)>, EngineError> {
    let mut markers = Vec::new();
    for name in list_dir(dir).await?.into_iter().filter(|n| n.starts_with(FLUSH_PREFIX)) {
        let modified = tokio::fs::metadata(dir.join(&name)).await.and_then(|m| m.modified());
        // A marker that vanished or has no time is skipped.
        if let Ok(modified) = modified {
            markers.push((name, modified.elapsed().unwrap_or_default()));
        }
    }
    Ok(markers)
}
