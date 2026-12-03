//! The bounded background uploader, with a disk spool for captures that
//! cannot be uploaded and a drain for shutdown.

mod spool;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::limits::{SPOOL_BYTES, UPLOAD_BYTES, UPLOAD_CAPTURES, UPLOAD_RETRIES};

use self::spool::Spool;
use super::seal::Seal;
use super::{SinkError, Store};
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
    /// The spool dropped a capture for space in this outage, and said so.
    spool_full: AtomicBool,
    /// The worker runs `Store::check` before its next upload.
    check: AtomicBool,
    /// Without a public key, nothing is written or uploaded.
    seal: Option<Seal>,
    /// This process sends the spooled captures.
    retries_spool: bool,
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

/// The store key with the subjects of the capture after it, separated by
/// spaces, and the sealed capture.
type Item = (String, Vec<u8>);

#[derive(Default, serde::Deserialize)]
struct Subjects {
    #[serde(default)]
    subjects: Vec<String>,
}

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
    pub fn start(
        store: Store,
        spool: PathBuf,
        retry: Duration,
        fault: bool,
        seal: Option<Seal>,
    ) -> Uploader {
        Uploader::launch(store, spool, Some(retry), fault, seal)
    }

    /// An uploader that never retries the spool, for `reproit run`. Its app
    /// retries the same spool. Two retrying processes each warned once for
    /// one outage (trial 12). A capture that fails here still goes to the
    /// spool, and the app sends it.
    pub fn start_without_spool_retry(store: Store, spool: PathBuf, seal: Option<Seal>) -> Uploader {
        Uploader::launch(store, spool, None, false, seal)
    }

    fn launch(
        store: Store,
        spool: PathBuf,
        retry: Option<Duration>,
        fault: bool,
        seal: Option<Seal>,
    ) -> Uploader {
        let shared = Arc::new(Shared {
            spool: Spool::new(spool),
            seal,
            retries_spool: retry.is_some(),
            ..Shared::default()
        });
        let worker = Arc::clone(&shared);
        let retry = retry.unwrap_or(SPOOL_RETRY);
        let work = move || run(&worker, &store, retry, fault);
        let thread = std::thread::Builder::new().name("reproit-upload".into());
        if thread.spawn(work).is_err() {
            shared.lock().worker_gone = true;
        }
        Uploader(shared)
    }

    /// Queues one capture. Returns false when it was dropped. After a drain
    /// started, the capture goes to the spool at once.
    pub fn submit(&self, key: String, bytes: &[u8]) -> bool {
        let shared = &self.0;
        let Some(Ok(sealed)) = shared.seal.as_ref().map(|seal| seal.seal(bytes)) else {
            shared.dropped.fetch_add(1, Relaxed);
            return false;
        };
        // The sealed capture hides its subjects, so they go in the key line.
        let subjects = serde_json::from_slice::<Subjects>(bytes)
            .unwrap_or_default()
            .subjects;
        let hex = |s: &String| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
        let line = std::iter::once(key).chain(subjects.into_iter().filter(hex));
        let item = Arc::new((line.collect::<Vec<_>>().join(" "), sealed));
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

    /// The public key that seals captures, also the record key of the
    /// journal (decision 176).
    pub(crate) fn seal(&self) -> Option<&Seal> {
        self.0.seal.as_ref()
    }

    pub(crate) fn probe_spool(&self) -> std::io::Result<()> {
        self.0.spool.probe()
    }

    /// The worker checks the sink once and logs one line with the result.
    /// The app never waits for it.
    pub fn check_sink(&self) {
        if self.0.seal.is_none() {
            return;
        }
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
        let full = evicted > 0 || matches!(stored, Ok(false)) && !self.disk.stopped();
        if full && !self.spool_full.swap(true, Relaxed) {
            let (dir, mib) = (self.spool.dir().display(), SPOOL_BYTES >> 20);
            eprintln!("reproit: the spool in {dir} is full ({mib} MiB): captures are dropped");
        }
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
            if !self.retries_spool {
                queue = self
                    .changed
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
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
    /// unless a drain took it first. Returns false when a failed item was
    /// dropped because the spool did not take it.
    fn finish(&self, sent: bool) -> bool {
        let mut queue = self.lock();
        let Some(item) = queue.in_flight.take() else {
            return true;
        };
        queue.bytes -= item.1.len();
        let mut kept = true;
        if sent {
            self.uploaded.fetch_add(1, Relaxed);
        } else {
            queue.spooling = true;
            drop(queue);
            kept = self.spool_item(&item);
            queue = self.lock();
            queue.spooling = false;
        }
        self.changed.notify_all();
        kept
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

/// What this process saw of the sink since its last line. In an outage,
/// `kept` is what the last warning said: failed captures wait in the spool.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SinkState {
    #[default]
    Working,
    Failing {
        kept: bool,
    },
    /// The sink took a capture after a failure. A new failure before the
    /// spool is empty is the same outage.
    Recovered {
        kept: bool,
    },
}

/// Uploads that fail after their retries, until the sink takes a capture
/// again and the spool is empty: one line when it starts and one when it
/// ends, never one per capture. Several processes share one spool (the app
/// and `reproit run`), so the process that sends the spooled captures can be
/// one that saw no failure. It prints the end line too (trial 10 saw none).
#[derive(Default)]
struct Outage {
    state: SinkState,
    /// Spooled captures this process sent since its last end line.
    sent: u64,
}

impl Outage {
    /// The line to log for one upload result, if any. `kept` is whether the
    /// failed capture is in the spool. One warning starts the outage. One
    /// more comes when the spool stops taking captures (a full disk), so no
    /// line says that captures wait while they are dropped.
    fn note(
        &mut self,
        result: &Result<(), SinkError>,
        spooled: bool,
        kept: bool,
    ) -> Option<String> {
        let Err(error) = result else {
            self.sent += u64::from(spooled);
            if let SinkState::Failing { kept } = self.state {
                self.state = SinkState::Recovered { kept };
            }
            return None;
        };
        let said = match self.state {
            SinkState::Failing { kept } | SinkState::Recovered { kept } => Some(kept),
            SinkState::Working => None,
        };
        let warn = said.is_none() || said == Some(true) && !kept;
        self.state = SinkState::Failing {
            kept: if warn { kept } else { said.unwrap_or(kept) },
        };
        let line = if kept {
            "reproit: uploads to the sink fail, captures wait in the spool"
        } else {
            "reproit: uploads to the sink fail and the spool cannot take captures: \
             captures are dropped"
        };
        warn.then(|| format!("{line}: {error}"))
    }

    /// The spool is empty. The outage ends when the sink took a capture
    /// after it, or when this process sent spooled captures.
    fn spool_empty(&mut self) -> Option<String> {
        let recovered = matches!(self.state, SinkState::Recovered { .. });
        let sent_now = self.sent > 0 && self.state == SinkState::Working;
        if !recovered && !sent_now {
            return None;
        }
        let sent = std::mem::take(&mut self.sent);
        self.state = SinkState::Working;
        let line = "reproit: uploads to the sink work again";
        Some(match sent {
            0 => line.to_owned(),
            1 => format!("{line}, 1 spooled capture sent"),
            sent => format!("{line}, {sent} spooled captures sent"),
        })
    }
}

fn run(shared: &Shared, store: &Store, retry: Duration, panic_in_thread: bool) {
    let _alive = Alive(shared);
    let (mut spool_due, mut outage) = (Instant::now(), Outage::default());
    let log = |line: Option<String>| line.into_iter().for_each(|line| eprintln!("{line}"));
    loop {
        match shared.next(spool_due) {
            Next::Stop => return,
            Next::Check => eprintln!("reproit: sink {}", health(store)),
            Next::Upload(item) => {
                assert!(!panic_in_thread, "injected fault: sink");
                let put = || put_capture(store, &item.0, &item.1);
                let sent = retried(put, || shared.lock().phase == Phase::Stopped);
                let kept = shared.finish(sent.is_ok());
                log(outage.note(&sent, false, kept));
                if sent.is_ok() {
                    spool_due = Instant::now();
                }
            }
            Next::RetrySpool => {
                let Some(claim) = shared.spool.claim() else {
                    let ended = outage.spool_empty();
                    shared.spool_full.fetch_and(ended.is_none(), Relaxed);
                    log(ended);
                    spool_due = Instant::now() + retry;
                    continue;
                };
                let sent = put_capture(store, &claim.key, &claim.bytes);
                // A failed spool upload leaves the capture in the spool.
                log(outage.note(&sent, true, true));
                if sent.is_ok() {
                    claim.done();
                    shared.uploaded.fetch_add(1, Relaxed);
                } else {
                    claim.release();
                    spool_due = Instant::now() + retry;
                }
            }
        }
    }
}

/// The index object of one subject in one capture.
pub fn subject_key(subject: &str, id: &str) -> String {
    format!("subjects/{subject}/{id}.json")
}

/// Puts one empty index object for each subject in the key line, then the
/// capture, so `remove --subject` finds it without reading the sink. An
/// index object without its capture is harmless, the reverse is not.
fn put_capture(store: &Store, line: &str, bytes: &[u8]) -> Result<(), SinkError> {
    let mut words = line.split(' ');
    let key = words.next().unwrap_or_default();
    let id = key
        .strip_prefix("captures/")
        .and_then(|name| name.strip_suffix(".json"));
    if let Some(id) = id {
        for subject in words {
            store.put(&subject_key(subject, id), b"")?;
        }
    }
    store.put(key, bytes)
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
fn retried<E>(mut put: impl FnMut() -> Result<(), E>, stopped: impl Fn() -> bool) -> Result<(), E> {
    let mut delay = RETRY_BASE;
    for _ in 0..UPLOAD_RETRIES {
        let error = match put() {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        std::thread::sleep(delay);
        delay *= 2;
        if stopped() {
            return Err(error);
        }
    }
    put()
}

#[cfg(test)]
mod tests {
    use reproit_record::limits::UPLOAD_DRAIN;

    use super::*;
    use crate::test_support::keys;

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
                    if attempts.get() == last {
                        Ok(())
                    } else {
                        Err(())
                    }
                },
                || false,
            )
            .is_ok()
        };
        // The last retry is attempt 4. Attempt 5 never happens.
        assert!(succeed_on(UPLOAD_RETRIES + 1));
        assert_eq!(attempts.get(), 4);
        assert!(!succeed_on(UPLOAD_RETRIES + 2));
        assert_eq!(attempts.get(), 4);
    }

    #[test]
    fn an_outage_logs_one_line_when_it_starts_and_one_when_it_ends() {
        let error = SinkError::Request(
            "S3",
            "PUT".into(),
            "http://minio:9000/captures/captures/a.json".into(),
            "503 SlowDown".into(),
            " Check [sink] endpoint".into(),
        );
        let (mut outage, ok, failed) = (Outage::default(), Ok(()), Err(error));
        assert_eq!(outage.spool_empty(), None, "no outage, no line");
        assert_eq!(outage.note(&ok, false, true), None);
        assert_eq!(outage.spool_empty(), None, "no spooled capture, no line");
        assert_eq!(
            outage.note(&failed, false, true).as_deref(),
            Some(
                "reproit: uploads to the sink fail, captures wait in the spool: S3 PUT \
                 http://minio:9000/captures/captures/a.json: 503 SlowDown. Check [sink] endpoint"
            )
        );
        for spooled in [false, true].repeat(50) {
            assert_eq!(
                outage.note(&failed, spooled, true),
                None,
                "one warning per outage"
            );
        }
        assert_eq!(outage.spool_empty(), None, "the sink still fails");
        assert_eq!(outage.note(&ok, true, true), None);
        assert_eq!(outage.note(&ok, true, true), None);
        // The sink failed again while the spool drained: the same outage.
        assert_eq!(outage.note(&failed, true, true), None);
        assert_eq!(outage.spool_empty(), None);
        assert_eq!(outage.note(&ok, false, true), None);
        assert_eq!(outage.note(&ok, true, true), None);
        let ended = outage.spool_empty();
        let line = "reproit: uploads to the sink work again, 3 spooled captures sent";
        assert_eq!(ended.as_deref(), Some(line));
        assert_eq!(outage.spool_empty(), None);
        assert!(
            outage.note(&failed, false, true).is_some(),
            "a new outage warns again"
        );
    }

    fn slow_down() -> Result<(), SinkError> {
        Err(SinkError::Check("503 SlowDown".into()))
    }

    #[test]
    fn a_process_that_sends_spooled_captures_says_so_also_without_the_outage() {
        // Trial 10: the app saw the outage and spooled 4 captures. Then
        // `reproit run`, which shares the spool and saw no failure, sent
        // them, and no line said so.
        let mut supervisor = Outage::default();
        for _ in 0..4 {
            assert_eq!(supervisor.note(&Ok(()), true, true), None);
        }
        let line = "reproit: uploads to the sink work again, 4 spooled captures sent";
        assert_eq!(supervisor.spool_empty().as_deref(), Some(line));
        assert_eq!(supervisor.spool_empty(), None);
        // The app sees the sink work again, with an empty spool.
        let mut app = Outage::default();
        assert!(app.note(&slow_down(), false, true).is_some());
        assert_eq!(app.note(&Ok(()), false, true), None);
        let line = "reproit: uploads to the sink work again";
        assert_eq!(app.spool_empty().as_deref(), Some(line));
        let mut one = Outage::default();
        assert_eq!(one.note(&Ok(()), true, true), None);
        let line = "reproit: uploads to the sink work again, 1 spooled capture sent";
        assert_eq!(one.spool_empty().as_deref(), Some(line));
    }

    #[test]
    fn an_outage_with_a_spool_that_cannot_be_written_says_captures_are_dropped() {
        let dropped = "reproit: uploads to the sink fail and the spool cannot take captures: \
                       captures are dropped: 503 SlowDown";
        let mut full = Outage::default();
        assert_eq!(
            full.note(&slow_down(), false, false).as_deref(),
            Some(dropped)
        );
        assert_eq!(full.note(&slow_down(), false, true), None);
        assert_eq!(full.note(&slow_down(), false, false), None);
        // The disk fills during the outage: one more warning, then no more.
        let mut later = Outage::default();
        let line = later.note(&slow_down(), false, true).unwrap();
        assert!(line.contains("captures wait in the spool"), "{line}");
        assert_eq!(later.note(&Ok(()), false, true), None);
        assert_eq!(
            later.note(&slow_down(), false, false).as_deref(),
            Some(dropped)
        );
        for kept in [true, false].repeat(10) {
            assert_eq!(later.note(&slow_down(), true, kept), None);
        }
    }

    #[test]
    fn a_failed_capture_that_the_spool_does_not_take_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let shared = Shared {
            spool: Spool::new(dir.path().join("spool")),
            ..Shared::default()
        };
        let in_flight = |shared: &Shared| {
            let item = Arc::new(("captures/a.json".to_owned(), b"{}".to_vec()));
            let mut queue = shared.lock();
            queue.bytes += item.1.len();
            queue.in_flight = Some(item);
        };
        in_flight(&shared);
        assert!(shared.finish(false), "the spool took it");
        let error = std::io::Error::from(std::io::ErrorKind::StorageFull);
        shared.disk.stop("spool", dir.path(), &error);
        in_flight(&shared);
        assert!(!shared.finish(false), "the disk is full");
        assert_eq!(
            (shared.spooled.load(Relaxed), shared.dropped.load(Relaxed)),
            (1, 1)
        );
    }

    #[test]
    fn a_full_spool_drops_captures_and_says_so_once() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _root) = stopped_store(dir.path());
        let uploader = Uploader::start(
            store,
            dir.path().join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        uploader.drain(Duration::ZERO);
        let size = usize::try_from(SPOOL_BYTES / 4).unwrap();
        for index in 0..4 {
            assert!(uploader.submit(format!("captures/{index}.json"), &vec![0; size - 8192]));
        }
        assert!(!uploader.0.spool_full.load(Relaxed));
        // One more capture evicts the oldest.
        assert!(uploader.submit("captures/4.json".into(), &vec![0; size - 8192]));
        assert!(uploader.0.spool_full.load(Relaxed));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn uploader_writes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let uploader = Uploader::start(
            store,
            dir.path().join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        assert!(uploader.submit("captures/b.json".into(), b"{}"));
        assert!(wait_until(Duration::from_secs(2), || uploader.uploaded() == 1));
        assert!(dir.path().join("captures/b.json").exists());
    }

    #[test]
    fn uploader_drops_above_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let uploader = Uploader::start(
            store,
            dir.path().join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        assert!(!uploader.submit("captures/big.json".into(), &vec![0; UPLOAD_BYTES + 1]));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn failed_upload_is_spooled_and_uploaded_when_the_sink_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let retry = Duration::from_millis(100);
        let uploader = Uploader::start(store, spool.clone(), retry, false, Some(keys().0.clone()));
        assert!(uploader.submit("captures/a.json".into(), b"{}"));
        assert!(wait_until(Duration::from_secs(5), || uploader.spooled() == 1));
        assert_eq!((files(&spool), uploader.uploaded()), (1, 0));
        std::fs::remove_file(&root).unwrap();
        assert!(wait_until(Duration::from_secs(5), || uploader.uploaded() == 1));
        assert!(root.join("captures/a.json").exists());
        assert_eq!((files(&spool), uploader.dropped()), (0, 0));
    }

    #[test]
    fn the_spool_and_the_store_hold_only_sealed_captures() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let seal = Some(keys().0.clone());
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, seal);
        let plain = b"{\"token\":\"raw\",\"subjects\":[\"ab12\",\"x y\"]}";
        assert!(uploader.submit("captures/a.json".into(), plain));
        assert_eq!(uploader.drain(Duration::ZERO), 1);
        let file = std::fs::read_dir(&spool)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = std::fs::read(file).unwrap();
        // The subjects stay readable for the index. A word that is not hex is dropped.
        let sealed = text.strip_prefix(&b"captures/a.json ab12\n"[..]).unwrap();
        assert!(sealed.starts_with(b"age-encryption.org/v1\n"));
        assert_eq!(keys().1.open(sealed).unwrap(), plain);

        std::fs::remove_file(&root).unwrap();
        let again = Uploader::start(Store::Local(root.clone()), spool, SPOOL_RETRY, false, None);
        assert!(wait_until(Duration::from_secs(5), || again.uploaded() == 1));
        assert!(root.join("subjects/ab12/a.json").is_file());
        let stored = std::fs::read(root.join("captures/a.json")).unwrap();
        assert_eq!(
            stored, sealed,
            "the spool upload sends the sealed bytes as they are"
        );
    }

    #[test]
    fn without_a_public_key_nothing_is_written_or_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, spool) = (dir.path().join("sink"), dir.path().join("spool"));
        let store = Store::Local(sink.clone());
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, None);
        uploader.check_sink();
        assert!(!uploader.submit("captures/a.json".into(), b"{}"));
        uploader.drain(Duration::from_millis(100));
        assert!(!uploader.submit("captures/b.json".into(), b"{}"));
        assert_eq!((uploader.dropped(), uploader.uploaded()), (2, 0));
        assert_eq!(
            (files(&sink), files(&spool)),
            (0, 0),
            "no capture and no check object"
        );
    }

    #[test]
    fn a_new_uploader_uploads_the_spool_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let first = Uploader::start(
            store,
            spool.clone(),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        assert!(first.submit("captures/a.json".into(), b"{}"));
        assert_eq!(first.drain(Duration::ZERO), 1);
        std::fs::remove_file(&root).unwrap();
        let second = Uploader::start(
            Store::Local(root.clone()),
            spool.clone(),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        assert!(wait_until(Duration::from_secs(5), || second.uploaded() == 1));
        assert_eq!(files(&spool), 0);
    }

    /// Trial 12: `reproit run` and its app both retried the shared spool, so
    /// one outage gave the warning twice. The supervisor uploader leaves the
    /// spool to the app, and still uploads and spools its own captures.
    #[test]
    fn the_supervisor_uploader_leaves_the_spool_to_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let seal = || Some(keys().0.clone());
        let app = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, seal());
        assert!(app.submit("captures/a.json".into(), b"{}"));
        assert_eq!(app.drain(Duration::ZERO), 1);
        std::fs::remove_file(&root).unwrap();
        let store = || Store::Local(root.clone());
        let supervisor = Uploader::start_without_spool_retry(store(), spool.clone(), seal());
        assert!(supervisor.submit("captures/b.json".into(), b"{}"));
        assert!(wait_until(Duration::from_secs(5), || supervisor.uploaded() == 1));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((files(&spool), supervisor.uploaded()), (1, 1));
        assert!(!root.join("captures/a.json").exists());
        let next_app = Uploader::start(store(), spool.clone(), SPOOL_RETRY, false, seal());
        assert!(wait_until(Duration::from_secs(5), || next_app.uploaded() == 1));
        assert_eq!(files(&spool), 0);
    }

    #[test]
    fn drain_returns_early_when_the_queue_empties() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(
            store,
            spool.clone(),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        for index in 0..UPLOAD_CAPTURES {
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}"));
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
        assert!(uploader.submit("captures/late.json".into(), b"{}"));
        assert_eq!((files(&spool), uploader.spooled()), (1, 1));
    }

    #[test]
    fn drain_spools_what_cannot_upload_after_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let uploader = Uploader::start(
            store,
            spool.clone(),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        for index in 0..UPLOAD_CAPTURES {
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}"));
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
        let uploader = Uploader::start(
            store,
            spool.clone(),
            SPOOL_RETRY,
            true,
            Some(keys().0.clone()),
        );
        assert!(uploader.submit("captures/a.json".into(), b"{}"));
        assert!(uploader.submit("captures/b.json".into(), b"{}"));
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert_eq!(uploader.drain(UPLOAD_DRAIN), 2);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
