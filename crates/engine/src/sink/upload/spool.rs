//! The disk spool: captures that could not be uploaded wait here, in the
//! journal directory, for a later retry.
//!
//! A file `<order>.capture` holds the store key, a newline, and the encoded
//! capture. `<order>` starts with the time in milliseconds, so names sort
//! from oldest to newest. Writes go to `<order>.tmp` and then a rename, so a
//! reader never sees a partial capture. Several processes can share one
//! directory: a process claims a file by renaming it to `<order>.claim`, and
//! only the process whose rename succeeds uploads it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reproit_record::limits::SPOOL_BYTES;

const PENDING: &str = "capture";
const CLAIMED: &str = "claim";
const PARTIAL: &str = "tmp";
/// A claim or partial file this old belongs to a process that ended. It is
/// much longer than one upload attempt.
const STALE: Duration = Duration::from_mins(10);

/// What happened to one capture written to the spool.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Written {
    pub(super) stored: bool,
    /// Older captures deleted to make room.
    pub(super) evicted: u64,
}

pub(super) struct Spool {
    dir: PathBuf,
    next: AtomicU64,
}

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

impl Spool {
    pub(super) fn new(dir: PathBuf) -> Spool {
        Spool {
            dir,
            next: AtomicU64::new(0),
        }
    }

    /// Writes one capture. When the spool would grow above `SPOOL_BYTES`,
    /// the oldest captures are deleted first.
    pub(super) fn write(&self, key: &str, bytes: &[u8]) -> Written {
        let size = (key.len() + 1 + bytes.len()) as u64;
        let mut written = Written {
            stored: false,
            evicted: 0,
        };
        if key.contains('\n') || size > SPOOL_BYTES {
            return written;
        }
        let Ok(mut files) = self.scan() else {
            return written;
        };
        let mut total: u64 = files.iter().map(|file| file.size).sum();
        files.retain(|file| file.pending);
        let mut oldest = files.iter();
        while total + size > SPOOL_BYTES {
            let Some(file) = oldest.next() else {
                return written;
            };
            if std::fs::remove_file(&file.path).is_ok() {
                written.evicted += 1;
            }
            total -= file.size;
        }
        let order = format!(
            "{:013}-{}-{:06}",
            now_ms(),
            std::process::id(),
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let partial = self.dir.join(format!("{order}.{PARTIAL}"));
        let mut content = Vec::with_capacity(bytes.len() + key.len() + 1);
        content.extend_from_slice(key.as_bytes());
        content.push(b'\n');
        content.extend_from_slice(bytes);
        written.stored = std::fs::create_dir_all(&self.dir).is_ok()
            && std::fs::write(&partial, content).is_ok()
            && std::fs::rename(&partial, partial.with_extension(PENDING)).is_ok();
        if !written.stored {
            let _ = std::fs::remove_file(&partial);
        }
        written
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
            let touched = std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|handle| handle.set_modified(SystemTime::now()));
            let content = std::fs::read(&path);
            let parsed = content.ok().and_then(|content| {
                let split = content.iter().position(|byte| *byte == b'\n')?;
                let key = String::from_utf8(content[..split].to_vec()).ok()?;
                Some((key, content[split + 1..].to_vec()))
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
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut files = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let mut path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let stale = metadata
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > STALE);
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
                files.push(File {
                    path,
                    size: metadata.len(),
                    pending,
                });
            }
        }
        files.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        Ok(files)
    }
}

struct File {
    path: PathBuf,
    size: u64,
    pending: bool,
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|ext| ext == extension)
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis())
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
    fn fill(extra: i64) -> (tempfile::TempDir, Spool, Vec<Written>) {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().to_path_buf());
        let file_bytes = SPOOL_BYTES / 8;
        let body = |size: u64| vec![b'x'; usize::try_from(size).unwrap() - KEY.len() - 1];
        let mut results = Vec::new();
        for _ in 0..7 {
            results.push(spool.write(KEY, &body(file_bytes)));
        }
        let last = file_bytes.checked_add_signed(extra).unwrap();
        results.push(spool.write(KEY, &body(last)));
        (dir, spool, results)
    }

    #[test]
    fn spool_holds_exactly_the_limit() {
        let (dir, _spool, results) = fill(0);
        assert!(results.iter().all(|w| w.stored && w.evicted == 0));
        assert_eq!(pending(dir.path()), 8);
    }

    #[test]
    fn one_byte_above_the_limit_evicts_the_oldest() {
        let (dir, spool, results) = fill(1);
        assert_eq!(results.last().unwrap().evicted, 1);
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
        assert!(first.write(KEY, b"{}").stored);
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
