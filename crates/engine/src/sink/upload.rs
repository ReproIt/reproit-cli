//! The bounded background uploader, with a disk spool for captures that
//! cannot be uploaded and a drain for shutdown.

mod spool;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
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

/// Sends captures to a store from a background thread, so the app never
/// waits. The queue is bounded by count and bytes. A capture that fails after
/// its retries waits in the spool, which the thread retries at start, after
/// each success, and every 30 seconds.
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
    /// The last sink check or upload failed.
    sink_down: AtomicBool,
    /// The worker runs `Store::check` before its next upload.
    check: AtomicBool,
    /// The worker retries the spool next, also before `SPOOL_RETRY`.
    retry_spool: AtomicBool,
    /// Without a public key, nothing is written or uploaded.
    seal: Option<Seal>,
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

/// The key line (the store key, then the subjects), the sealed capture, and
/// its file in the spool.
type Item = (String, Vec<u8>, Option<PathBuf>);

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
        let mut shared = Shared::default();
        (shared.spool, shared.seal) = (Spool::new(spool), seal);
        let shared = Arc::new(shared);
        let worker = Arc::clone(&shared);
        let work = move || run(&worker, &store, retry, fault);
        let thread = std::thread::Builder::new().name("reproit-upload".into());
        if thread.spawn(work).is_err() {
            shared.lock().worker_gone = true;
        }
        Uploader(shared)
    }

    /// Queues one capture, and returns false when it was dropped. It goes to the
    /// spool first, so a kill does not lose it (decision 327). After a drain, with
    /// a full queue, or `durable`, it waits only in the spool. With no spool (a
    /// full disk) only the queue holds it, and `durable` drops it.
    pub fn submit(&self, key: String, bytes: &[u8], durable: bool) -> bool {
        let shared = &self.0;
        let Some(Ok(sealed)) = shared.seal.as_ref().map(|seal| seal.seal(bytes)) else {
            shared.dropped.fetch_add(1, Relaxed);
            return false;
        };
        // The sealed capture hides its subjects, so they go in the key line.
        let parsed: Subjects = serde_json::from_slice(bytes).unwrap_or_default();
        let hex = |s: &String| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
        let subjects = parsed.subjects.into_iter().filter(hex);
        let line = std::iter::once(key).chain(subjects);
        let line = line.collect::<Vec<_>>().join(" ");
        // Under the lock, so the spool retry of the worker never takes the
        // file of a capture that the queue sends.
        let mut queue = shared.lock();
        let copy = shared.spool_copy(&line, &sealed);
        let size = sealed.len();
        let full = queue.items.len() >= UPLOAD_CAPTURES || queue.bytes + size > UPLOAD_BYTES;
        if queue.phase != Phase::Open || durable || full {
            let stored = shared.count(copy.is_some());
            shared.retry_spool.fetch_or(stored, Relaxed);
            // The lock orders the flag before the worker's next wait.
            drop(queue);
            shared.changed.notify_all();
            return stored;
        }
        queue.bytes += size;
        queue.items.push_back(Arc::new((line, sealed, copy)));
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

    /// Whether the spool can take new files.
    pub fn disk(&self) -> &Disk {
        &self.0.disk
    }

    /// A failed upload would be dropped now: the sink and the spool both fail.
    pub(crate) fn drops_failures(&self) -> bool {
        self.0.disk.stopped() && self.0.sink_down.load(Relaxed)
    }

    /// The public key that seals captures, also the record key of the
    /// journal (decision 176).
    pub(crate) fn seal(&self) -> Option<&Seal> {
        self.0.seal.as_ref()
    }

    /// Probes the spool, also before a capture needs it. Returns whether it
    /// can take new files. A failure stops it, as a failed write does.
    pub(crate) fn check_spool(&self) -> bool {
        let shared = &self.0;
        let Some(Err(error)) = shared.seal.as_ref().map(|_| shared.spool.probe()) else {
            return true;
        };
        shared.disk.stop("spool", shared.spool.dir(), &error);
        false
    }

    /// The worker checks the sink once and logs one line with the result.
    /// The app never waits for it.
    pub fn check_sink(&self) {
        if self.0.seal.is_some() {
            self.0.check.store(true, Relaxed);
            self.0.changed.notify_all();
        }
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

    /// Writes one capture to the spool, and returns its file. While writing
    /// is stopped, nothing is written.
    fn spool_copy(&self, key: &str, bytes: &[u8]) -> Option<PathBuf> {
        let written = (!self.disk.stopped()).then(|| self.spool.write(key, bytes));
        let (stored, evicted) = written.unwrap_or((Ok(None), 0));
        let full = evicted > 0 || matches!(stored, Ok(None)) && !self.disk.stopped();
        if full && !self.spool_full.swap(true, Relaxed) {
            let (dir, mib) = (self.spool.dir().display(), SPOOL_BYTES >> 20);
            eprintln!("reproit: the spool in {dir} is full ({mib} MiB): captures are dropped");
        }
        self.dropped.fetch_add(evicted, Relaxed);
        stored.unwrap_or_else(|error| {
            self.disk.stop("spool", self.spool.dir(), &error);
            None
        })
    }

    /// Keeps a queued capture in the spool. One with a spool file is there
    /// already, or another process sends it from there.
    fn spool_item(&self, (key, bytes, copy): &Item) -> bool {
        self.count(copy.is_some() || self.spool_copy(key, bytes).is_some())
    }

    /// Counts a capture that the spool keeps, or else a dropped one.
    fn count(&self, stored: bool) -> bool {
        let counter = if stored { &self.spooled } else { &self.dropped };
        counter.fetch_add(1, Relaxed);
        stored
    }

    /// The spool file of a capture in the queue, which the queue sends.
    fn queued(&self, path: &Path) -> bool {
        let queue = self.lock();
        let mut items = queue.items.iter().chain(&queue.in_flight);
        items.any(|item| item.2.as_deref() == Some(path))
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
            let retry = left.is_zero() || self.retry_spool.swap(false, Relaxed);
            if queue.phase == Phase::Open && retry {
                return Next::RetrySpool;
            }
            let wait = left.max(Duration::from_millis(1));
            let waited = self.changed.wait_timeout(queue, wait);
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
            if let Some(copy) = &item.2 {
                let _ = std::fs::remove_file(copy);
            }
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

/// What this process saw of the sink since its last line. `kept`: the last
/// warning said that failed captures wait in the spool.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SinkState {
    #[default]
    Working,
    Failing(bool),
    /// The sink took a capture after a failure. A new failure before the
    /// spool is empty is the same outage.
    Recovered(bool),
}

/// One line when uploads start to fail, and one when the sink takes a capture
/// again and the spool is empty, also from a process that saw no failure.
#[derive(Default)]
struct Outage {
    state: SinkState,
    /// Spooled captures this process sent since its last end line.
    sent: u64,
}

impl Outage {
    /// The line to log for one upload result. `kept`: the failed capture is
    /// in the spool. One more warning comes when the spool stops taking
    /// captures, so no line says that captures wait while they are dropped.
    fn note(&mut self, sent: &Result<(), SinkError>, spooled: bool, kept: bool) -> Option<String> {
        let Err(error) = sent else {
            self.sent += u64::from(spooled);
            if let SinkState::Failing(kept) = self.state {
                self.state = SinkState::Recovered(kept);
            }
            return None;
        };
        let said = match self.state {
            SinkState::Failing(kept) | SinkState::Recovered(kept) => Some(kept),
            SinkState::Working => None,
        };
        let warn = said.is_none() || said == Some(true) && !kept;
        let shown = if warn { kept } else { said.unwrap_or(kept) };
        self.state = SinkState::Failing(shown);
        let wait = ", captures wait in the spool";
        let lost = " and the spool cannot take captures: captures are dropped";
        let fate = if kept { wait } else { lost };
        warn.then(|| format!("reproit: uploads to the sink fail{fate}: {error}"))
    }

    /// The spool is empty. The outage ends when the sink took a capture
    /// after it, or when this process sent spooled captures.
    fn spool_empty(&mut self) -> Option<String> {
        let recovered = matches!(self.state, SinkState::Recovered(_));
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
            Next::Check => eprintln!("reproit: sink {}", health(shared, store)),
            Next::Upload(item) => {
                assert!(!panic_in_thread, "injected fault: sink");
                let put = || put_capture(store, &item.0, &item.1);
                let sent = retried(put, || shared.lock().phase == Phase::Stopped);
                let kept = shared.finish(sent.is_ok());
                shared.sink_down.store(sent.is_err(), Relaxed);
                log(outage.note(&sent, false, kept));
                if sent.is_ok() {
                    spool_due = Instant::now();
                }
            }
            Next::RetrySpool => {
                let Some(claim) = shared.spool.claim(|path| shared.queued(path)) else {
                    let ended = outage.spool_empty();
                    shared.spool_full.fetch_and(ended.is_none(), Relaxed);
                    log(ended);
                    spool_due = Instant::now() + retry;
                    continue;
                };
                let sent = put_capture(store, &claim.key, &claim.bytes);
                shared.sink_down.store(sent.is_err(), Relaxed);
                // A failed spool upload leaves the capture in the spool.
                log(outage.note(&sent, true, true));
                if sent.is_ok() {
                    claim.done();
                    shared.uploaded.fetch_add(1, Relaxed);
                } else {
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
    let name = key.strip_prefix("captures/");
    if let Some(id) = name.and_then(|name| name.strip_suffix(".json")) {
        for subject in words {
            store.put(&subject_key(subject, id), b"")?;
        }
    }
    store.put(key, bytes)
}

/// The result of `Store::check`: all steps passed, or the first error.
fn health(shared: &Shared, store: &Store) -> String {
    let checked = store.check();
    let failed = (checked.iter()).find_map(|(step, result)| Some((step, result.as_ref().err()?)));
    shared.sink_down.store(failed.is_some(), Relaxed);
    match failed {
        None => format!("{}: write, read, list, delete ok", store.describe()),
        Some((step, error)) => format!("check: {step} failed: {error}"),
    }
}

/// One attempt and at most `UPLOAD_RETRIES` more, with a growing pause.
fn retried<E>(mut put: impl FnMut() -> Result<(), E>, stopped: impl Fn() -> bool) -> Result<(), E> {
    let mut delay = RETRY_BASE;
    for _ in 0..UPLOAD_RETRIES {
        let Err(error) = put() else { return Ok(()) };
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
        Err(SinkError::Failed("503 SlowDown".into()))
    }

    #[test]
    fn a_process_that_sends_spooled_captures_says_so_also_without_the_outage() {
        // Trial 10: one process saw the outage and spooled 4 captures. Then
        // a process that shares the spool and saw no failure sent them, and
        // no line said so.
        let mut sender = Outage::default();
        for _ in 0..4 {
            assert_eq!(sender.note(&Ok(()), true, true), None);
        }
        let line = "reproit: uploads to the sink work again, 4 spooled captures sent";
        assert_eq!(sender.spool_empty().as_deref(), Some(line));
        assert_eq!(sender.spool_empty(), None);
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
            let item = Arc::new(("captures/a.json".to_owned(), b"{}".to_vec(), None));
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
            assert!(uploader.submit(
                format!("captures/{index}.json"),
                &vec![0; size - 8192],
                false
            ));
        }
        assert!(!uploader.0.spool_full.load(Relaxed));
        // One more capture evicts the oldest.
        assert!(uploader.submit("captures/4.json".into(), &vec![0; size - 8192], false));
        assert!(uploader.0.spool_full.load(Relaxed));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn uploader_writes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let spool = dir.path().join("spool");
        let seal = Some(keys().0.clone());
        let uploader = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, seal);
        assert!(uploader.submit("captures/b.json".into(), b"{}", false));
        assert!(wait_until(Duration::from_secs(2), || uploader.uploaded() == 1));
        assert!(dir.path().join("captures/b.json").exists());
        assert_eq!(files(&spool), 0, "the upload deletes the spool file");
    }

    #[test]
    fn a_queued_capture_is_in_the_spool_before_its_upload_ends() {
        // Trial 51: the sink was down, and a kill while the queue retried
        // the upload lost the capture (decision 327). The injected fault
        // ends the worker before its upload, as a kill does.
        let dir = tempfile::tempdir().unwrap();
        let (root, spool) = (dir.path().join("sink"), dir.path().join("spool"));
        let seal = Some(keys().0.clone());
        let store = || Store::Local(root.clone());
        let killed = Uploader::start(store(), spool.clone(), SPOOL_RETRY, true, seal.clone());
        assert!(killed.submit("captures/a.json".into(), b"{}", false));
        assert_eq!(files(&spool), 1, "on disk when submit returns");
        assert_eq!((killed.uploaded(), killed.spooled()), (0, 0));
        let next = Uploader::start(store(), spool.clone(), SPOOL_RETRY, false, seal);
        assert!(wait_until(Duration::from_secs(5), || next.uploaded() == 1));
        assert!(root.join("captures/a.json").is_file());
        assert_eq!(files(&spool), 0);
    }

    #[test]
    fn a_capture_above_the_queue_bound_waits_in_the_spool() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let seal = Some(keys().0.clone());
        let uploader = Uploader::start(store, dir.path().join("spool"), SPOOL_RETRY, false, seal);
        let big = vec![0; UPLOAD_BYTES + 1];
        assert!(uploader.submit("captures/big.json".into(), &big, false));
        assert_eq!((uploader.spooled(), uploader.dropped()), (1, 0));
        assert!(wait_until(Duration::from_secs(5), || uploader.uploaded() == 1));
        // With no spool, only the queue can hold it, and it is too large.
        let error = std::io::Error::from(std::io::ErrorKind::StorageFull);
        uploader.0.disk.stop("spool", dir.path(), &error);
        assert!(!uploader.submit("captures/big2.json".into(), &big, false));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn failed_upload_is_spooled_and_uploaded_when_the_sink_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let retry = Duration::from_millis(100);
        let uploader = Uploader::start(store, spool.clone(), retry, false, Some(keys().0.clone()));
        assert!(uploader.submit("captures/a.json".into(), b"{}", false));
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
        assert!(uploader.submit("captures/a.json".into(), plain, false));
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
        assert!(!uploader.submit("captures/a.json".into(), b"{}", false));
        uploader.drain(Duration::from_millis(100));
        assert!(!uploader.submit("captures/b.json".into(), b"{}", false));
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
        assert!(first.submit("captures/a.json".into(), b"{}", false));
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
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}", false));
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
        assert!(uploader.submit("captures/late.json".into(), b"{}", false));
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
            assert!(uploader.submit(format!("captures/{index}.json"), b"{}", false));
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
                    .is_some()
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

    /// The other process of the claim tests (trial 54). It claims the spool
    /// file, says so, and then exits or waits for a kill, without a release.
    #[test]
    #[ignore = "the claiming process of the spool claim tests"]
    fn spool_claimer() {
        let Ok(spool) = std::env::var("REPROIT_TEST_SPOOL") else {
            return;
        };
        let spool = Spool::new(spool.into());
        let claimed = (0..500).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            spool.claim(|_| false)
        });
        println!("claimed {}", claimed.is_some());
        if std::env::var("REPROIT_TEST_EXIT").is_ok() {
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Runs `spool_claimer` on the spool until it holds the claim, then lets
    /// it exit, as a health check process does, or kills it with SIGKILL.
    fn claim_in_another_process(spool: &Path, exit: bool) {
        use std::io::BufRead;
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--ignored", "--exact", "sink::upload::tests::spool_claimer"]);
        command
            .args(["--nocapture"])
            .env("REPROIT_TEST_SPOOL", spool);
        if exit {
            command.env("REPROIT_TEST_EXIT", "1");
        }
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut lines = out.lines().map_while(Result::ok);
        let said = lines.find(|line| line.starts_with("claimed"));
        if !exit {
            child.kill().unwrap();
        }
        child.wait().unwrap();
        assert_eq!(said.as_deref(), Some("claimed true"));
    }

    #[test]
    fn a_spool_claim_of_a_process_that_exited_uploads_when_the_sink_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let retry = Duration::from_millis(100);
        let uploader = Uploader::start(store, spool.clone(), retry, false, Some(keys().0.clone()));
        assert!(uploader.submit("captures/a.json".into(), b"{}", true));
        claim_in_another_process(&spool, true);
        std::fs::remove_file(&root).unwrap();
        assert!(wait_until(Duration::from_secs(5), || uploader.uploaded() == 1));
        assert!(root.join("captures/a.json").exists());
        assert_eq!(files(&spool), 0);
    }

    #[test]
    fn a_spool_claim_of_a_killed_process_uploads_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let (store, root) = stopped_store(dir.path());
        let spool = dir.path().join("spool");
        let seal = Some(keys().0.clone());
        let first = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, seal.clone());
        assert!(first.submit("captures/a.json".into(), b"{}", true));
        assert_eq!(first.drain(Duration::ZERO), 0);
        claim_in_another_process(&spool, false);
        std::fs::remove_file(&root).unwrap();
        let store = Store::Local(root.clone());
        let second = Uploader::start(store, spool.clone(), SPOOL_RETRY, false, seal);
        assert!(wait_until(Duration::from_secs(5), || second.uploaded() == 1));
        assert!(root.join("captures/a.json").exists());
        assert_eq!(files(&spool), 0);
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
        assert!(uploader.submit("captures/a.json".into(), b"{}", false));
        assert!(uploader.submit("captures/b.json".into(), b"{}", false));
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert_eq!(uploader.drain(UPLOAD_DRAIN), 2);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
