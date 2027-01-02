//! The size quota of a capture folder, and the flush markers in it. Both keep their state in
//! memory, so that a capture write costs the same in a folder of any size. Other processes can
//! write to the folder too, so the folder is read again after a fixed share of new bytes.

use std::collections::{BinaryHeap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use reproit_record::TraceId;

use crate::EngineError;
use crate::sink::{blocking, has_ext, random_tag};

/// A dot file in the sink folder that asks every service on this folder to flush a trace. It
/// starts with a dot, so `check_name` and `list` never show it.
const FLUSH_PREFIX: &str = ".flush-";
/// How long a flush marker stays. A watcher polls in well under a second.
const FLUSH_TTL: Duration = Duration::from_secs(60);
/// The most trace IDs that one marker scan or Cloud flush reply gives.
pub(crate) const MAX_FLUSHES: usize = 1_000;
/// Markers that one process keeps at once. Past this the oldest goes before its time.
const MAX_MARKERS: usize = 65_536;
/// Files that one scan picks for eviction, oldest first. It bounds the memory of the state.
const MAX_OLDEST: usize = 4_096;
/// The folder is read again after this share of the quota in new bytes.
const RESCAN_SHARE: u64 = 8;

/// What the last scan found, and the writes since.
struct Tracked {
    total: u64,
    since_scan: u64,
    oldest: VecDeque<(String, u64)>,
}

/// Deletes the oldest captures of one folder down to `max_bytes`.
pub(crate) struct Quota {
    max_bytes: u64,
    /// Bytes written and not yet in `tracked`.
    written: AtomicU64,
    /// `None` until the first scan.
    tracked: tokio::sync::Mutex<Option<Tracked>>,
    evicted: AtomicU64,
}

impl Quota {
    pub(crate) fn new(max_bytes: u64) -> Self {
        let (written, evicted) = (AtomicU64::new(0), AtomicU64::new(0));
        Self { max_bytes, written, tracked: tokio::sync::Mutex::default(), evicted }
    }

    /// The files that this process removed. A file that another one removed first does not count.
    pub(crate) fn evicted(&self) -> u64 {
        self.evicted.load(Ordering::Relaxed)
    }

    /// Counts the new file `keep` and deletes older ones while the folder is over the quota. One
    /// caller does that at a time. The others leave their bytes to it and go on.
    pub(crate) async fn wrote(&self, dir: &Path, keep: &str) -> Result<(), EngineError> {
        // A sink path that is the kept checks folder must never lose a file to the quota. A
        // `checks/` folder inside the sink is safe, since only files at the top level are pruned.
        if self.max_bytes == u64::MAX || dir.ends_with("checks") {
            return Ok(());
        }
        if has_ext(keep, "cap") {
            let len = tokio::fs::metadata(dir.join(keep)).await.map_or(0, |meta| meta.len());
            self.written.fetch_add(len, Ordering::AcqRel);
        }
        let Ok(mut tracked) = self.tracked.try_lock() else { return Ok(()) };
        let rescan_at = self.max_bytes / RESCAN_SHARE;
        loop {
            // A file written during a scan can count twice. That only makes the next scan early.
            let new = self.written.swap(0, Ordering::AcqRel);
            if let Some(known) = tracked.as_mut() {
                known.total += new;
                known.since_scan += new;
            }
            let known = match tracked.as_mut() {
                Some(known) if known.since_scan < rescan_at => known,
                _ => tracked.insert(scan(dir, keep).await?),
            };
            if known.total <= self.max_bytes {
                return Ok(());
            }
            if known.oldest.is_empty() {
                *known = scan(dir, keep).await?;
            }
            if known.oldest.is_empty() {
                return Ok(());
            }
            while known.total > self.max_bytes
                && let Some((name, len)) = known.oldest.pop_front()
            {
                if claim_and_remove(dir, &name).await? {
                    self.evicted.fetch_add(1, Ordering::Relaxed);
                }
                known.total = known.total.saturating_sub(len);
            }
        }
    }
}

/// The size of all captures in `dir`, and the oldest ones without `keep`.
async fn scan(dir: &Path, keep: &str) -> Result<Tracked, EngineError> {
    let (dir, keep) = (dir.to_owned(), keep.to_owned());
    blocking(move || {
        let (mut total, mut oldest) = (0, BinaryHeap::new());
        // Only captures count, so other files in a custom sink path stay. Temp files of writes in
        // flight start with a dot, so `has_ext` skips them. Another process can delete a file at
        // any time, so a missing file is skipped.
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Some(meta) = entry.metadata().ok().filter(|m| m.is_file() && has_ext(&name, "cap"))
            else {
                continue;
            };
            total += meta.len();
            if name != keep {
                oldest.push((meta.modified()?, name, meta.len()));
                if oldest.len() > MAX_OLDEST {
                    oldest.pop();
                }
            }
        }
        let oldest = oldest.into_sorted_vec().into_iter().map(|(_, name, len)| (name, len));
        Ok(Tracked { total, since_scan: 0, oldest: oldest.collect() })
    })
    .await
}

/// Removes `dir/name` and returns whether this call was the one that removed it. Concurrent
/// `unlink` calls on one path can all report success on some file systems, so the file is first
/// renamed to a private name. A rename has exactly one winner. A dot name is never listed.
async fn claim_and_remove(dir: &Path, name: &str) -> Result<bool, EngineError> {
    let claimed = dir.join(format!(".{name}.{}.evict", random_tag()));
    let from = dir.join(name);
    blocking(move || match std::fs::rename(from, &claimed) {
        Ok(()) => std::fs::remove_file(&claimed).map(|()| true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    })
    .await
}

/// The flush markers that this process must remove, oldest first. `None` before the first one.
#[derive(Default)]
pub(crate) struct Markers(Arc<Mutex<Option<VecDeque<PathBuf>>>>);

impl Markers {
    /// Asks the services that share `dir` to flush `trace`, and prunes the markers past their
    /// TTL. The first call also takes over the markers that an earlier process left.
    pub(crate) async fn signal(&self, dir: &Path, trace: &TraceId) -> Result<(), EngineError> {
        let (dir, markers) = (dir.to_owned(), Arc::clone(&self.0));
        let marker = dir.join(format!("{FLUSH_PREFIX}{trace}"));
        blocking(move || {
            let mut markers = markers.lock().unwrap_or_else(PoisonError::into_inner);
            let queue = match &mut *markers {
                Some(queue) => queue,
                none => {
                    none.insert(flush_markers(&dir)?.into_iter().map(|(path, _)| path).collect())
                }
            };
            // The marker is empty, so a plain write is enough and no reader can see a torn file.
            std::fs::write(&marker, b"")?;
            queue.push_back(marker);
            while let Some(oldest) = queue.front() {
                // A marker that another process pruned first has no age.
                let live = age(oldest).is_some_and(|age| age < FLUSH_TTL);
                if live && queue.len() <= MAX_MARKERS {
                    break;
                }
                let _ = std::fs::remove_file(oldest);
                queue.pop_front();
            }
            Ok(())
        })
        .await
    }
}

/// The trace IDs of the live flush markers in `dir`.
pub(crate) async fn flush_signals(dir: &Path) -> Result<Vec<TraceId>, EngineError> {
    let dir = dir.to_owned();
    let markers = blocking(move || flush_markers(&dir)).await?;
    let live = markers.into_iter().filter(|(_, age)| *age < FLUSH_TTL);
    let id = |path: PathBuf| {
        let name = path.file_name()?.to_str()?.strip_prefix(FLUSH_PREFIX)?.to_owned();
        TraceId::try_from(name).ok()
    };
    Ok(live.filter_map(|(path, _)| id(path)).take(MAX_FLUSHES).collect())
}

fn age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok()?;
    Some(SystemTime::now().duration_since(modified).unwrap_or_default())
}

/// The markers of `dir` with their age, oldest first. One that vanished or has no time is skipped.
fn flush_markers(dir: &Path) -> std::io::Result<Vec<(PathBuf, Duration)>> {
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut markers = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|name| name.starts_with(FLUSH_PREFIX))
            && let Some(age) = age(&entry.path())
        {
            markers.push((entry.path(), age));
        }
    }
    markers.sort_by_key(|(_, age)| std::cmp::Reverse(*age));
    Ok(markers)
}
