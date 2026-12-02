//! The disk spool: captures that could not be uploaded wait here, in the
//! journal directory, for a later retry.
//!
//! A file `<order>.capture` holds the store key line (the key and the
//! subjects), a newline, and the sealed capture. `<order>` starts with the time in milliseconds, so names sort
//! from oldest to newest. Writes go to `<order>.tmp` and then a rename, so a
//! reader never sees a partial capture. Several processes can share one
//! directory: a process claims a file by renaming it to `<order>.claim`, and
//! only the process whose rename succeeds uploads it.

use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reproit_record::limits::SPOOL_BYTES;

const PENDING: &str = "capture";
const CLAIMED: &str = "claim";
const PARTIAL: &str = "tmp";
/// A claim or partial file this old belongs to a process that ended. It is
/// much longer than one upload attempt.
const STALE: Duration = Duration::from_mins(10);

/// The spool directory, and the sequence number of the next file.
#[derive(Default)]
pub(super) struct Spool(PathBuf, AtomicU64);

/// A spool file this process claimed.
pub(super) struct Claim {
    path: PathBuf,
    pub(super) key: String,
    pub(super) bytes: Vec<u8>,
}

impl Claim {
    /// The claimed capture is in the store.
    pub(super) fn done(self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// The upload failed: the capture waits for the next retry.
    pub(super) fn release(self) {
        let _ = std::fs::rename(&self.path, self.path.with_extension(PENDING));
    }
}

struct File {
    path: PathBuf,
    len: u64,
    pending: bool,
}

impl Spool {
    pub(super) fn new(dir: PathBuf) -> Spool {
        Spool(dir, AtomicU64::new(0))
    }

    /// Writes one capture. When the spool would grow above `SPOOL_BYTES`,
    /// the oldest captures are deleted first. Returns whether the capture
    /// was stored (not when it is above the bound), or why the directory
    /// cannot be written, and the number of older captures deleted.
    pub(super) fn write(&self, key: &str, bytes: &[u8]) -> (std::io::Result<bool>, u64) {
        let size = (key.len() + 1 + bytes.len()) as u64;
        if key.contains('\n') || size > SPOOL_BYTES {
            return (Ok(false), 0);
        }
        let files = match self.scan() {
            Ok(files) => files,
            Err(error) => return (Err(error), 0),
        };
        let (mut total, mut evicted) = (files.iter().map(|file| file.len).sum::<u64>(), 0);
        for file in files.iter().filter(|file| file.pending) {
            if total + size <= SPOOL_BYTES {
                break;
            }
            evicted += u64::from(std::fs::remove_file(&file.path).is_ok());
            total -= file.len;
        }
        if total + size > SPOOL_BYTES {
            return (Ok(false), evicted);
        }
        let partial = self.partial();
        let content = [key.as_bytes(), b"\n", bytes].concat();
        let written = write_private(&partial, &content)
            .and_then(|()| std::fs::rename(&partial, partial.with_extension(PENDING)));
        if written.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        (written.map(|()| true), evicted)
    }

    /// Whether the directory takes new data again, from a one-byte file.
    pub(super) fn probe(&self) -> std::io::Result<()> {
        let partial = self.partial();
        let written = write_private(&partial, b"\n");
        let _ = std::fs::remove_file(&partial);
        written
    }

    pub(super) fn dir(&self) -> &Path {
        &self.0
    }

    fn partial(&self) -> PathBuf {
        let ms = UNIX_EPOCH.elapsed().map_or(0, |time| time.as_millis());
        let (pid, sequence) = (std::process::id(), self.1.fetch_add(1, Relaxed));
        self.0
            .join(format!("{ms:013}-{pid}-{sequence:06}.{PARTIAL}"))
    }

    /// No pending or claimed capture. A directory that cannot be read is
    /// not empty.
    pub(super) fn is_empty(&self) -> bool {
        self.scan().is_ok_and(|files| files.is_empty())
    }

    /// Claims the oldest pending capture. `None` when the spool is empty.
    pub(super) fn claim(&self) -> Option<Claim> {
        for file in self.scan().ok()?.into_iter().filter(|file| file.pending) {
            let path = file.path.with_extension(CLAIMED);
            if std::fs::rename(&file.path, &path).is_err() {
                // Another process claimed it first.
                continue;
            }
            // The age of a claim is its modified time, which a rename keeps.
            let touched = std::fs::File::options().write(true).open(&path);
            let touched = touched.and_then(|handle| handle.set_modified(SystemTime::now()));
            let parsed = std::fs::read(&path).ok().and_then(|content| {
                let (key, bytes) = content.split_at(content.iter().position(|b| *b == b'\n')?);
                Some((String::from_utf8(key.to_vec()).ok()?, bytes[1..].to_vec()))
            });
            match (touched, parsed) {
                (Ok(()), Some((key, bytes))) => return Some(Claim { path, key, bytes }),
                // Not readable: it can never upload.
                _ => drop(std::fs::remove_file(&path)),
            }
        }
        None
    }

    /// Every spool file, oldest first. Stale claims become pending again and
    /// stale partial files are deleted.
    fn scan(&self) -> std::io::Result<Vec<File>> {
        let entries = match std::fs::read_dir(&self.0) {
            Err(error) if error.kind() == NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut files = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let (mut path, Ok(metadata)) = (entry.path(), entry.metadata()) else {
                continue;
            };
            let old = |time: SystemTime| time.elapsed().is_ok_and(|age| age > STALE);
            let stale = metadata.modified().is_ok_and(old);
            let mut pending = has_extension(&path, PENDING);
            if stale && has_extension(&path, PARTIAL) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if stale && has_extension(&path, CLAIMED) {
                let target = path.with_extension(PENDING);
                pending = std::fs::rename(&path, &target).is_ok();
                path = target;
            }
            if pending || has_extension(&path, CLAIMED) {
                let len = metadata.len();
                files.push(File { path, len, pending });
            }
        }
        files.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        Ok(files)
    }
}

/// Only the app user can read it, like the journal.
fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = crate::journal::create_private(path)?;
    std::io::Write::write_all(&mut file, content)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|ext| ext == extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "captures/x.json";

    fn pending(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| has_extension(&entry.path(), PENDING))
                .count()
        })
    }

    /// Fills the spool to `extra` bytes above or below the real limit with
    /// eight files, then checks what one more file evicts.
    fn fill(extra: i64) -> (tempfile::TempDir, Spool, Vec<(bool, u64)>) {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let file_bytes = SPOOL_BYTES / 8;
        let body = |size: u64| vec![b'x'; usize::try_from(size).unwrap() - KEY.len() - 1];
        let write = |size| {
            let (stored, evicted) = spool.write(KEY, &body(size));
            (stored.unwrap(), evicted)
        };
        let mut results: Vec<_> = (0..7).map(|_| write(file_bytes)).collect();
        results.push(write(file_bytes.checked_add_signed(extra).unwrap()));
        (dir, spool, results)
    }

    #[test]
    fn spool_holds_exactly_the_limit() {
        let (dir, _spool, results) = fill(0);
        assert!(
            results
                .iter()
                .all(|&(stored, evicted)| stored && evicted == 0)
        );
        assert_eq!(pending(dir.path()), 8);
    }

    #[test]
    fn one_byte_above_the_limit_evicts_the_oldest() {
        let (dir, spool, results) = fill(1);
        assert_eq!(results.last().unwrap().1, 1);
        assert_eq!(pending(dir.path()), 7);
        // The oldest is gone: the first claim is the second file written.
        let claim = spool.claim().unwrap();
        assert!(claim.path.to_string_lossy().contains("-000001."));
    }

    #[test]
    fn a_claimed_file_is_uploaded_once() {
        let dir = tempfile::tempdir().unwrap();
        let first = Spool::new(dir.path().to_path_buf());
        let second = Spool::new(dir.path().to_path_buf());
        assert!(first.write(KEY, b"{}").0.unwrap());
        let claim = first.claim().unwrap();
        assert_eq!(
            (claim.key.as_str(), claim.bytes.as_slice()),
            (KEY, &b"{}"[..])
        );
        assert!(second.claim().is_none());
        claim.release();
        let claim = second.claim().unwrap();
        claim.done();
        assert!(first.claim().is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
