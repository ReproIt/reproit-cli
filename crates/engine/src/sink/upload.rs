//! The bounded background uploader, with a disk spool for captures that
//! cannot be uploaded and a drain for shutdown.

mod spool;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::limits::{UPLOAD_BYTES, UPLOAD_CAPTURES, UPLOAD_RETRIES};

use self::spool::Spool;
use super::Store;
use crate::disk::Disk;

const RETRY_BASE: Duration = Duration::from_millis(200);
pub const SPOOL_RETRY: Duration = Duration::from_secs(30);
/// How long a drain waits for the worker to finish writing to the spool.
const SPOOL_WRITE: Duration = Duration::from_secs(1);

/// Sends captures to a store from a background thread. The queue is bounded
/// by count and bytes, and a full queue drops the capture and counts it, so
/// the app never waits. A capture that fails after its retries goes to the
/// spool, which the thread retries at start, after each success, and every
/// 30 seconds.
pub struct Uploader(Arc<Shared>);

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
    spool: Spool,
    disk: Disk,
    dropped: AtomicU64,
    uploaded: AtomicU64,
    spooled: AtomicU64,
    /// The worker runs `Store::check` before its next upload.
    check: AtomicBool,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Arc<Item>>,
    /// Bytes of the queued items and the item in flight.
    bytes: usize,
    in_flight: Option<Arc<Item>>,
    /// The worker writes a failed item to the spool.
    spooling: bool,
    phase: Phase,
    worker_gone: bool,
}

/// The store key and the capture.
type Item = (String, Vec<u8>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
enum Phase {
    #[default]
    Open,
    /// Shutdown: queued items still upload, new captures go to the spool.
    Draining,
    /// No upload starts any more.
    Stopped,
}

enum Next {
    Check,
    Upload(Arc<Item>),
    RetrySpool,
    Stop,
}

impl Uploader {
    pub fn start(store: Store, spool: PathBuf, retry: Duration, fault: bool) -> Uploader {
        let shared = Arc::new(Shared {
            spool: Spool::new(spool),
            ..Shared::default()
        });
        let worker = Arc::clone(&shared);
        let work = move || run(&worker, &store, retry, fault);
        let thread = std::thread::Builder::new().name("reproit-upload".into());
        if thread.spawn(work).is_err() {
            shared.lock().worker_gone = true;
        }
        Uploader(shared)
    }

    /// Queues one capture. Returns false when it was dropped. After a drain
    /// started, the capture goes to the spool at once.
    pub fn submit(&self, key: String, bytes: Vec<u8>) -> bool {
        let (item, shared) = (Arc::new((key, bytes)), &self.0);
        let mut queue = shared.lock();
        if queue.phase != Phase::Open {
            drop(queue);
            return shared.spool_item(&item);
        }
        let size = item.1.len();
        if queue.items.len() >= UPLOAD_CAPTURES || queue.bytes + size > UPLOAD_BYTES {
            shared.dropped.fetch_add(1, Relaxed);
            return false;
        }
        queue.bytes += size;
        queue.items.push_back(item);
        shared.changed.notify_all();
        true
    }

    /// Shutdown: stops new uploads from starting, waits at most `limit` for
    /// the queue to empty, then writes what is left to the spool. Later
    /// captures go to the spool. Returns the number of captures it spooled.
    pub fn drain(&self, limit: Duration) -> usize {
        let (shared, changed) = (&self.0, &self.0.changed);
        let mut queue = shared.lock();
        queue.phase = queue.phase.max(Phase::Draining);
        let busy = |q: &mut Queue| {
            !q.worker_gone && (!q.items.is_empty() || q.in_flight.is_some() || q.spooling)
        };
        let waited = changed.wait_timeout_while(queue, limit, busy);
        let mut queue = waited.unwrap_or_else(PoisonError::into_inner).0;
        queue.phase = Phase::Stopped;
        let mut rest: Vec<Arc<Item>> = queue.items.drain(..).collect();
        rest.extend(queue.in_flight.take());
        queue.bytes = 0;
        changed.notify_all();
        drop(changed.wait_timeout_while(queue, SPOOL_WRITE, |q| q.spooling));
        rest.iter().filter(|item| shared.spool_item(item)).count()
    }

    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Relaxed)
    }

    pub fn uploaded(&self) -> u64 {
        self.0.uploaded.load(Relaxed)
    }

    pub fn spooled(&self) -> u64 {
        self.0.spooled.load(Relaxed)
    }

    /// Whether the journal directory can be written: the spool shares it.
    pub fn disk(&self) -> &Disk {
        &self.0.disk
    }

    pub(crate) fn probe_spool(&self) -> std::io::Result<()> {
        self.0.spool.probe()
    }

    /// The worker checks the sink once and logs one line with the result.
    /// The app never waits for it.
    pub fn check_sink(&self) {
        self.0.check.store(true, Relaxed);
        self.0.changed.notify_all();
    }

    /// No capture waits in the spool directory, from any process.
    pub fn spool_empty(&self) -> bool {
        self.0.spool.is_empty()
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// While writing is stopped, the capture is dropped without a write.
    fn spool_item(&self, (key, bytes): &Item) -> bool {
        let (stored, evicted) = if self.disk.stopped() {
            (Ok(false), 0)
        } else {
            self.spool.write(key, bytes)
        };
        let stored = stored.unwrap_or_else(|error| {
            self.disk.stop("spool", self.spool.dir(), &error);
            false
        });
        self.dropped.fetch_add(evicted, Relaxed);
        let counter = if stored { &self.spooled } else { &self.dropped };
        counter.fetch_add(1, Relaxed);
        stored
    }

    fn next(&self, spool_due: Instant) -> Next {
        let mut queue = self.lock();
        loop {
            if queue.phase == Phase::Stopped {
                return Next::Stop;
            }
            if self.check.swap(false, Relaxed) {
                return Next::Check;
            }
            if let Some(item) = queue.items.pop_front() {
                queue.in_flight = Some(Arc::clone(&item));
                return Next::Upload(item);
            }
            let left = spool_due.saturating_duration_since(Instant::now());
            if queue.phase == Phase::Open && left.is_zero() {
                return Next::RetrySpool;
            }
            let left = left.max(Duration::from_millis(1));
            let waited = self.changed.wait_timeout(queue, left);
            queue = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// The worker is done with its item. A failed item goes to the spool,
    /// unless a drain took it first.
    fn finish(&self, sent: bool) {
        let mut queue = self.lock();
        let Some(item) = queue.in_flight.take() else {
            return;
        };
        queue.bytes -= item.1.len();
        if sent {
            self.uploaded.fetch_add(1, Relaxed);
        } else {
            queue.spooling = true;
            drop(queue);
            self.spool_item(&item);
            queue = self.lock();
            queue.spooling = false;
        }
        self.changed.notify_all();
    }
}

/// Marks the worker as gone when it ends, also by a panic, so a drain does
/// not wait for it.
struct Alive<'a>(&'a Shared);

impl Drop for Alive<'_> {
    fn drop(&mut self) {
        self.0.lock().worker_gone = true;
        self.0.changed.notify_all();
    }
}

fn run(shared: &Shared, store: &Store, retry: Duration, panic_in_thread: bool) {
    let _alive = Alive(shared);
    let mut spool_due = Instant::now();
    loop {
        match shared.next(spool_due) {
            Next::Stop => return,
            Next::Check => eprintln!("reproit: sink {}", health(store)),
            Next::Upload(item) => {
                assert!(!panic_in_thread, "injected fault: sink");
                let put = || store.put(&item.0, &item.1).is_ok();
                let sent = retried(put, || shared.lock().phase == Phase::Stopped);
                shared.finish(sent);
                if sent {
                    // The sink works again.
                    spool_due = Instant::now();
                }
            }
            Next::RetrySpool => match shared.spool.claim() {
                Some(claim) if store.put(&claim.key, &claim.bytes).is_ok() => {
                    claim.done();
                    shared.uploaded.fetch_add(1, Relaxed);
                }
                claim => {
                    claim.into_iter().for_each(spool::Claim::release);
                    spool_due = Instant::now() + retry;
                }
            },
        }
    }
}

/// The result of `Store::check`: all steps passed, or the first error.
fn health(store: &Store) -> String {
    let checked = store.check();
    let failed = checked
        .iter()
        .find_map(|(step, result)| Some((step, result.as_ref().err()?)));
    match failed {
        None => format!("{}: write, read, list, delete ok", store.describe()),
        Some((step, error)) => format!("check: {step} failed: {error}"),
    }
}

/// One attempt and at most `UPLOAD_RETRIES` more, with a growing pause.
fn retried(mut put: impl FnMut() -> bool, stopped: impl Fn() -> bool) -> bool {
    let mut delay = RETRY_BASE;
    for _ in 0..UPLOAD_RETRIES {
        if put() {
            return true;
        }
        std::thread::sleep(delay);
        delay *= 2;
        if stopped() {
            return false;
        }
    }
    put()
}

#[cfg(test)]
mod tests {
    use reproit_record::limits::UPLOAD_DRAIN;

    use super::*;

    fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    fn files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).map_or(0, Iterator::count)
    }

    /// A local store whose root is a regular file, so each put fails until
    /// the file is removed.
    fn stopped_store(dir: &std::path::Path) -> (Store, PathBuf) {
        let root = dir.join("store");
        std::fs::write(&root, b"").unwrap();
        (Store::Local(root.clone()), root)
    }

    #[test]
    fn uploads_retry_three_times_and_no_more() {
        assert_eq!(UPLOAD_RETRIES, 3);
        let attempts = std::cell::Cell::new(0);
        let succeed_on = |last: u32| {
            attempts.set(0);
            retried(
                || {
                    attempts.set(attempts.get() + 1);
                    attempts.get() == last
                },
                || false,
            )
        };
        // The last retry is attempt 4. Attempt 5 never happens.
        assert!(succeed_on(UPLOAD_RETRIES + 1));
        assert_eq!(attempts.get(), 4);
        assert!(!succeed_on(UPLOAD_RETRIES + 2));
        assert_eq!(attempts.get(), 4);
    }

    #[test]
    fn uploader_writes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let uploader = Uploader::start(store, dir.path().join("spool"), SPOOL_RETRY, false);
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        assert!(wait_until(Duration::from_secs(2), || uploader.uploaded() == 1));
        assert!(dir.path().join("captures/b.json").exists());
    }

    #[test]
    fn uploader_drops_above_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let uploader = Uploader::start(store, dir.path().join("spool"), SPOOL_RETRY, false);
        assert!(!uploader.submit("captures/big.json".into(), vec![0; UPLOAD_BYTES + 1]));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn failed_upload_is_spooled_and_uploaded_when_the_sink_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let retry = Duration::from_millis(100);
        let uploader = Uploader::start(store, spool.clone(), retry, false);
        assert!(uploader.submit("captures/a.json".into(), b"{}".to_vec()));
        assert!(wait_until(Duration::from_secs(5), || uploader.spooled() == 1));
        assert_eq!((files(&spool), uploader.uploaded()), (1, 0));
        std::fs::remove_file(&root).unwrap();
        assert!(wait_until(Duration::from_secs(5), || uploader.uploaded() == 1));
        assert!(root.join("captures/a.json").exists());
        assert_eq!((files(&spool), uploader.dropped()), (0, 0));
    }

    #[test]
    fn a_new_uploader_uploads_the_spool_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let first = Uploader::start(store, spool.clone(), SPOOL_RETRY, false);
        assert!(first.submit("captures/a.json".into(), b"{}".to_vec()));
        assert_eq!(first.drain(Duration::ZERO), 1);
        std::fs::remove_file(&root).unwrap();
        let second = Uploader::start(
            Store::Local(root.clone()),
            spool.clone(),
            SPOOL_RETRY,
            false,
        );
        assert!(wait_until(Duration::from_secs(5), || second.uploaded() == 1));
        assert_eq!(files(&spool), 0);
    }

    #[test]
    fn drain_returns_early_when_the_queue_empties() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, false);
        for index in 0..UPLOAD_CAPTURES {
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}".to_vec()));
        }
        let started = Instant::now();
        assert_eq!(uploader.drain(UPLOAD_DRAIN), 0);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(uploader.uploaded(), UPLOAD_CAPTURES as u64);
        // After the drain, a capture goes to the spool, not the store.
        assert!(uploader.submit("captures/late.json".into(), b"{}".to_vec()));
        assert_eq!((files(&spool), uploader.spooled()), (1, 1));
    }

    #[test]
    fn drain_spools_what_cannot_upload_after_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, false);
        for index in 0..UPLOAD_CAPTURES {
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}".to_vec()));
        }
        let started = Instant::now();
        uploader.drain(UPLOAD_DRAIN);
        let elapsed = started.elapsed();
        // After the wait, the drain writes each capture to the spool. The
        // design bounds the wait, not the disk: on the Windows VM one spool
        // file with its owner-only ACL took about 40 ms (decision 122).
        let other = Spool::new(dir.path().join("timing"));
        let writing = Instant::now();
        for index in 0..UPLOAD_CAPTURES {
            assert!(
                other
                    .write(&format!("captures/{index}.json"), b"{}")
                    .0
                    .unwrap()
            );
        }
        let writing = writing.elapsed();
        eprintln!("drain of a stopped sink took {elapsed:?}, spool writes {writing:?}");
        assert!(elapsed >= UPLOAD_DRAIN, "{elapsed:?}");
        assert!(
            elapsed < UPLOAD_DRAIN + writing + Duration::from_millis(300),
            "{elapsed:?}, spool writes {writing:?}"
        );
        assert_eq!(files(&spool), UPLOAD_CAPTURES);
        assert_eq!(uploader.spooled(), UPLOAD_CAPTURES as u64);
        assert_eq!((uploader.uploaded(), uploader.dropped()), (0, 0));
    }

    #[test]
    fn drain_does_not_wait_for_a_worker_that_died() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, true);
        assert!(uploader.submit("captures/a.json".into(), b"{}".to_vec()));
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert_eq!(uploader.drain(UPLOAD_DRAIN), 2);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
