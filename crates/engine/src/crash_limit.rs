//! The per-group limit for crash captures: at most one capture per error
//! group (`ErrorIdentity::key`) per `FAILURE_INTERVAL`, as for failures.
//!
//! A failure limit in memory is enough for a process that lives on. A crash
//! loop starts a new process each time (`restart: on-failure` restarts the
//! supervisor too), so the limit is kept in a file in the journal directory,
//! next to the journals it limits. The supervisor and the next start both
//! read the journals there, so both use the same file.
//!
//! Bounds: the file holds at most `CRASH_GROUPS` groups and `FILE_BYTES`
//! bytes, and entries older than the interval are dropped at each write. The
//! lock waits at most `LOCK_TRIES` times `LOCK_WAIT`. A file that is too
//! large, does not parse, or cannot be locked counts as empty, and the
//! reporter keeps its own groups in memory. So a damaged file costs at most
//! one more capture per group, and never stops a crash report.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reproit_record::limits::{CRASH_GROUPS, FAILURE_INTERVAL};

use crate::journal::create_private;

/// The group of every sealed crash object. Its route is sealed with the
/// record key, so the reporter cannot tell one operation from another.
pub(crate) const SEALED_GROUP: &str = "crashed:sealed";
const FILE_NAME: &str = "crash-limit.json";
/// Each entry is a key of at most `KEY_CHARS` and a time, about 40 bytes.
const FILE_BYTES: u64 = 64 * 1024;
const KEY_CHARS: usize = 64;
const LOCK_TRIES: u32 = 50;
const LOCK_WAIT: Duration = Duration::from_millis(10);

/// When each group last gave a crash capture, in Unix milliseconds.
type Seen = HashMap<String, u64>;

pub(crate) struct CrashLimit {
    path: PathBuf,
    /// The groups this reporter admitted, so the limit holds in this
    /// process also when the file cannot be used.
    memory: Seen,
}

impl CrashLimit {
    pub(crate) fn new(journal_dir: &Path) -> CrashLimit {
        CrashLimit {
            path: journal_dir.join(FILE_NAME),
            memory: Seen::new(),
        }
    }

    /// True when a crash capture of group `key` may be made at `now_ms`.
    /// An admitted group is stored at once, before its capture is made, so a
    /// reader that starts meanwhile does not report it too.
    pub(crate) fn admit(&mut self, key: &str, now_ms: u64) -> bool {
        let file = self.locked();
        let mut seen = file.as_ref().map(read).unwrap_or_default();
        for (group, at) in &self.memory {
            let entry = seen.entry(group.clone()).or_default();
            *entry = (*entry).max(*at);
        }
        let admitted = decide(&mut seen, key, now_ms);
        if let Some(file) = file {
            // A failed write leaves at most one more capture per group.
            let _ = write(&file, &seen);
        }
        self.memory = seen;
        admitted
    }

    /// The limit file, opened and locked, or `None` when it cannot be.
    fn locked(&self) -> Option<File> {
        let opened = OpenOptions::new().read(true).write(true).open(&self.path);
        let file = match opened {
            Ok(file) => file,
            // Another reader can create it first.
            Err(_) => create_private(&self.path)
                .or_else(|_| OpenOptions::new().read(true).write(true).open(&self.path))
                .ok()?,
        };
        for _ in 0..LOCK_TRIES {
            if file.try_lock().is_ok() {
                return Some(file);
            }
            std::thread::sleep(LOCK_WAIT);
        }
        None
    }
}

/// The limit itself, with no file: admits `key` when it gave no capture in
/// the interval, and drops the groups that are older.
fn decide(seen: &mut Seen, key: &str, now_ms: u64) -> bool {
    let interval_ms = u64::try_from(FAILURE_INTERVAL.as_millis()).unwrap_or(u64::MAX);
    // A time after now comes from a clock that went back. It is dropped, so
    // a clock change cannot stop a group for longer than one interval.
    let recent = |at: u64| at <= now_ms && now_ms - at < interval_ms;
    seen.retain(|_, at| recent(*at));
    if seen.contains_key(key) {
        return false;
    }
    if seen.len() >= CRASH_GROUPS
        && let Some(oldest) = seen
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(k, _)| k.clone())
    {
        seen.remove(&oldest);
    }
    seen.insert(key.chars().take(KEY_CHARS).collect(), now_ms);
    true
}

fn read(mut file: &File) -> Seen {
    let mut bytes = Vec::new();
    let read = Read::take(&mut file, FILE_BYTES + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > FILE_BYTES {
        return Seen::new();
    }
    let mut seen: Seen = serde_json::from_slice(&bytes).unwrap_or_default();
    seen.retain(|key, _| key.chars().count() <= KEY_CHARS);
    if seen.len() > CRASH_GROUPS {
        return Seen::new();
    }
    seen
}

fn write(mut file: &File, seen: &Seen) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(seen).map_err(std::io::Error::other)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE_MS: u64 = 60_000;

    #[test]
    fn one_capture_per_group_per_interval_across_reporters() {
        let dir = tempfile::tempdir().unwrap();
        let start = 1_000_000;
        // Each reporter stands for one process of a crash loop.
        assert!(CrashLimit::new(dir.path()).admit("a", start));
        assert!(!CrashLimit::new(dir.path()).admit("a", start + MINUTE_MS - 1));
        assert!(CrashLimit::new(dir.path()).admit("b", start + 1));
        assert!(CrashLimit::new(dir.path()).admit("a", start + MINUTE_MS));
    }

    #[test]
    fn the_file_holds_at_most_the_group_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut limit = CrashLimit::new(dir.path());
        for group in 0..=CRASH_GROUPS {
            assert!(limit.admit(&format!("g{group}"), 1_000 + group as u64));
        }
        let file = File::open(dir.path().join(FILE_NAME)).unwrap();
        let seen = read(&file);
        assert_eq!(seen.len(), CRASH_GROUPS);
        // The oldest group went first, so it gives a capture again.
        assert!(!seen.contains_key("g0"));
        assert!(seen.contains_key(&format!("g{CRASH_GROUPS}")));
        assert!(CrashLimit::new(dir.path()).admit("g0", 2_000));
        assert!(!CrashLimit::new(dir.path()).admit("g5", 2_000));
    }

    #[test]
    fn a_damaged_or_oversized_file_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(CrashLimit::new(dir.path()).admit("a", 5));
        assert!(!CrashLimit::new(dir.path()).admit("a", 6));
        let at_limit = vec![b' '; usize::try_from(FILE_BYTES).unwrap()];
        std::fs::write(&path, [b"{}".as_slice(), &at_limit[2..]].concat()).unwrap();
        assert!(read(&File::open(&path).unwrap()).is_empty());
        std::fs::write(&path, [at_limit.as_slice(), b"{}"].concat()).unwrap();
        assert!(read(&File::open(&path).unwrap()).is_empty());
        // The file is rewritten, so the limit holds again.
        assert!(CrashLimit::new(dir.path()).admit("a", 7));
        assert!(!CrashLimit::new(dir.path()).admit("a", 8));
    }

    #[test]
    fn a_missing_directory_keeps_the_limit_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        // A directory below a regular file can never be made.
        let mut limit = CrashLimit::new(&file.join("journal"));
        assert!(limit.admit("a", 1));
        assert!(!limit.admit("a", 2));
    }

    #[test]
    fn a_time_from_a_clock_that_went_back_is_dropped() {
        let mut seen = Seen::from([("a".to_owned(), 10 * MINUTE_MS)]);
        assert!(decide(&mut seen, "a", MINUTE_MS));
        assert_eq!(seen["a"], MINUTE_MS);
    }

    #[test]
    fn a_held_lock_falls_back_to_memory_after_its_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut limit = CrashLimit::new(dir.path());
        assert!(limit.admit("a", 1));
        let other = File::open(dir.path().join(FILE_NAME)).unwrap();
        other.lock().unwrap();
        let started = std::time::Instant::now();
        assert!(!limit.admit("a", 2));
        assert!(limit.admit("b", 3));
        assert!(started.elapsed() >= LOCK_WAIT * LOCK_TRIES);
    }
}
