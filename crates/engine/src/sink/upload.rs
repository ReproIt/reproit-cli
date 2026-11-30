//! The bounded background uploader, with a disk spool for captures that
//! cannot be uploaded and a drain for shutdown.

mod spool;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::limits::{UPLOAD_BYTES, UPLOAD_CAPTURES, UPLOAD_RETRIES};

use self::spool::Spool;
use super::Store;

const RETRY_BASE: Duration = Duration::from_millis(200);
/// How often the spool is retried while the sink fails.
const SPOOL_RETRY: Duration = Duration::from_secs(30);
/// How long a drain waits for the worker to finish writing to the spool.
const SPOOL_WRITE: Duration = Duration::from_secs(1);

/// Sends captures to a store from a background thread. The queue is bounded
/// by count and bytes, and a full queue drops the capture and counts it, so
/// the app never waits. A capture that fails after its retries goes to the
/// spool, which the thread retries at start, after each success, and every
/// 30 seconds.
pub struct Uploader {
    shared: Arc<Shared>,
}

struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
    spool: Spool,
    dropped: AtomicU64,
    uploaded: AtomicU64,
    spooled: AtomicU64,
}

struct Queue {
    items: VecDeque<Arc<Item>>,
    /// Bytes of the queued items and the item in flight.
    bytes: usize,
    in_flight: Option<Arc<Item>>,
    /// The worker writes a failed item to the spool.
    spooling: bool,
    phase: Phase,
    worker_alive: bool,
}

struct Item {
    key: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    /// Shutdown: queued items still upload, new captures go to the spool.
    Draining,
    /// No upload starts any more.
    Stopped,
}

enum Next {
    Upload(Arc<Item>),
    RetrySpool,
    Stop,
}

impl Uploader {
    /// Starts the upload thread. `spool` is the spool directory.
    pub fn start(store: Store, spool: PathBuf, panic_in_thread: bool) -> Uploader {
        Uploader::start_with(store, spool, SPOOL_RETRY, panic_in_thread)
    }

    fn start_with(store: Store, spool: PathBuf, retry: Duration, fault: bool) -> Uploader {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                in_flight: None,
                spooling: false,
                phase: Phase::Open,
                worker_alive: true,
            }),
            changed: Condvar::new(),
            spool: Spool::new(spool),
            dropped: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            spooled: AtomicU64::new(0),
        });
        let worker = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("reproit-upload".into())
            .spawn(move || run(&worker, &store, retry, fault));
        if spawned.is_err() {
            shared.lock().worker_alive = false;
        }
        Uploader { shared }
    }

    /// Queues one capture. Returns false when it was dropped. After a drain
    /// started, the capture goes to the spool at once.
    pub fn submit(&self, key: String, bytes: Vec<u8>) -> bool {
        let item = Arc::new(Item { key, bytes });
        let mut queue = self.shared.lock();
        if queue.phase != Phase::Open {
            drop(queue);
            return self.shared.spool_item(&item);
        }
        let size = item.bytes.len();
        if queue.items.len() >= UPLOAD_CAPTURES || queue.bytes + size > UPLOAD_BYTES {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        queue.bytes += size;
        queue.items.push_back(item);
        self.shared.changed.notify_all();
        true
    }

    /// Shutdown: stops new uploads from starting, waits at most `limit` for
    /// the queue to empty, then writes what is left to the spool. Later
    /// captures go to the spool. Returns the number of captures it spooled.
    pub fn drain(&self, limit: Duration) -> usize {
        let deadline = Instant::now() + limit;
        let mut queue = self.shared.lock();
        if queue.phase == Phase::Open {
            queue.phase = Phase::Draining;
        }
        while queue.worker_alive
            && (!queue.items.is_empty() || queue.in_flight.is_some() || queue.spooling)
        {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            queue = self.shared.wait(queue, left);
        }
        queue.phase = Phase::Stopped;
        let mut rest: Vec<Arc<Item>> = queue.items.drain(..).collect();
        rest.extend(queue.in_flight.take());
        queue.bytes = 0;
        self.shared.changed.notify_all();
        let deadline = Instant::now() + SPOOL_WRITE;
        while queue.spooling && Instant::now() < deadline {
            queue = self.shared.wait(queue, SPOOL_WRITE);
        }
        drop(queue);
        rest.iter()
            .filter(|item| self.shared.spool_item(item))
            .count()
    }

    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    pub fn uploaded(&self) -> u64 {
        self.shared.uploaded.load(Ordering::Relaxed)
    }

    /// Captures written to the spool.
    pub fn spooled(&self) -> u64 {
        self.shared.spooled.load(Ordering::Relaxed)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, queue: MutexGuard<'a, Queue>, limit: Duration) -> MutexGuard<'a, Queue> {
        self.changed
            .wait_timeout(queue, limit)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn spool_item(&self, item: &Item) -> bool {
        let written = self.spool.write(&item.key, &item.bytes);
        self.dropped.fetch_add(written.evicted, Ordering::Relaxed);
        let counter = if written.stored {
            &self.spooled
        } else {
            &self.dropped
        };
        counter.fetch_add(1, Ordering::Relaxed);
        written.stored
    }

    /// Waits for the next job of the worker.
    fn next(&self, spool_due: Instant) -> Next {
        let mut queue = self.lock();
        loop {
            if queue.phase == Phase::Stopped {
                return Next::Stop;
            }
            if let Some(item) = queue.items.pop_front() {
                queue.in_flight = Some(Arc::clone(&item));
                return Next::Upload(item);
            }
            let left = spool_due.saturating_duration_since(Instant::now());
            if queue.phase == Phase::Open && left.is_zero() {
                return Next::RetrySpool;
            }
            queue = self.wait(queue, left.max(Duration::from_millis(1)));
        }
    }

    /// The worker is done with its item. A failed item goes to the spool,
    /// unless a drain took it first.
    fn finish(&self, sent: bool) {
        let mut queue = self.lock();
        let Some(item) = queue.in_flight.take() else {
            return;
        };
        queue.bytes -= item.bytes.len();
        if sent {
            self.uploaded.fetch_add(1, Ordering::Relaxed);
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
        self.0.lock().worker_alive = false;
        self.0.changed.notify_all();
    }
}

fn run(shared: &Shared, store: &Store, retry: Duration, panic_in_thread: bool) {
    let _alive = Alive(shared);
    let mut spool_due = Instant::now();
    loop {
        match shared.next(spool_due) {
            Next::Stop => return,
            Next::Upload(item) => {
                assert!(!panic_in_thread, "injected fault: sink");
                let sent = upload(shared, store, &item);
                shared.finish(sent);
                if sent {
                    // The sink works again.
                    spool_due = Instant::now();
                }
            }
            Next::RetrySpool => {
                let Some(claim) = shared.spool.claim() else {
                    spool_due = Instant::now() + retry;
                    continue;
                };
                if store.put(&claim.key, &claim.bytes).is_ok() {
                    claim.done();
                    shared.uploaded.fetch_add(1, Ordering::Relaxed);
                } else {
                    claim.release();
                    spool_due = Instant::now() + retry;
                }
            }
        }
    }
}

fn upload(shared: &Shared, store: &Store, item: &Item) -> bool {
    retried(
        || store.put(&item.key, &item.bytes).is_ok(),
        || shared.lock().phase == Phase::Stopped,
    )
}

/// One attempt and at most `UPLOAD_RETRIES` more, with a growing pause.
fn retried(mut put: impl FnMut() -> bool, stopped: impl Fn() -> bool) -> bool {
    let mut delay = RETRY_BASE;
    for attempt in 0..=UPLOAD_RETRIES {
        if attempt > 0 {
            std::thread::sleep(delay);
            delay *= 2;
            if stopped() {
                return false;
            }
        }
        if put() {
            return true;
        }
    }
    false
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
        let uploader = Uploader::start(store, dir.path().join("spool"), false);
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        assert!(wait_until(Duration::from_secs(2), || uploader.uploaded() == 1));
        assert!(dir.path().join("captures/b.json").exists());
    }

    #[test]
    fn uploader_drops_above_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let uploader = Uploader::start(store, dir.path().join("spool"), false);
        assert!(!uploader.submit("captures/big.json".into(), vec![0; UPLOAD_BYTES + 1]));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn failed_upload_is_spooled_and_uploaded_when_the_sink_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let retry = Duration::from_millis(100);
        let uploader = Uploader::start_with(store, spool.clone(), retry, false);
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
        let first = Uploader::start(store, spool.clone(), false);
        assert!(first.submit("captures/a.json".into(), b"{}".to_vec()));
        assert_eq!(first.drain(Duration::ZERO), 1);
        std::fs::remove_file(&root).unwrap();
        let second = Uploader::start(Store::Local(root.clone()), spool.clone(), false);
        assert!(wait_until(Duration::from_secs(5), || second.uploaded() == 1));
        assert_eq!(files(&spool), 0);
    }

    #[test]
    fn drain_returns_early_when_the_queue_empties() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(store, spool.clone(), false);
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
        let uploader = Uploader::start(store, spool.clone(), false);
        for index in 0..UPLOAD_CAPTURES {
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}".to_vec()));
        }
        let started = Instant::now();
        uploader.drain(UPLOAD_DRAIN);
        let elapsed = started.elapsed();
        eprintln!("drain of a stopped sink took {elapsed:?}");
        assert!(elapsed >= UPLOAD_DRAIN, "{elapsed:?}");
        assert!(
            elapsed < UPLOAD_DRAIN + Duration::from_millis(300),
            "{elapsed:?}"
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
        let uploader = Uploader::start(store, spool.clone(), true);
        assert!(uploader.submit("captures/a.json".into(), b"{}".to_vec()));
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert_eq!(uploader.drain(UPLOAD_DRAIN), 2);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
