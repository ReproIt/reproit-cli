//! Where sealed captures live: a local directory, an S3-compatible bucket, or Repro It Cloud.

use std::path::{Path, PathBuf};

use crate::{CloudSink, EngineError, S3Sink};

/// Object names are plain file names so that no name can leave the directory or prefix.
pub(crate) fn check_name(name: &str) -> Result<(), EngineError> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(EngineError::InvalidName(name.to_owned())) }
}

/// A valid object name with the extension `ext`. Dot-named temp files never match.
pub(crate) fn has_ext(name: &str, ext: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| e == ext) && check_name(name).is_ok()
}

pub enum Sink {
    Local { dir: PathBuf },
    S3(S3Sink),
    Cloud(CloudSink),
}

/// Eight random bytes in hex, to make a private file name.
pub(crate) fn random_tag() -> String {
    let mut tag = [0u8; 8];
    crate::os_random(&mut tag);
    hex::encode(tag)
}

/// Runs file work on a blocking thread as one job, so that a write costs one thread switch.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, EngineError> {
    let done = tokio::task::spawn_blocking(work).await;
    Ok(done.map_err(std::io::Error::other)??)
}

/// Writes `dir/name` atomically: readers see the old object or the new one.
pub(crate) async fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), EngineError> {
    check_name(name)?;
    let (dir, target, bytes) = (dir.to_owned(), dir.join(name), bytes.to_vec());
    let temp = dir.join(format!(".{name}.{}.tmp", random_tag()));
    blocking(move || {
        let write = || std::fs::write(&temp, &bytes);
        let written = match write() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&dir).and_then(|()| write())
            }
            other => other,
        };
        written.and_then(|()| std::fs::rename(&temp, target)).inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
    })
    .await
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
