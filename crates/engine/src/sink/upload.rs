//! The bounded background uploader.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use reproit_record::limits::{UPLOAD_BYTES, UPLOAD_CAPTURES, UPLOAD_RETRIES};

use super::Store;

const RETRY_BASE: Duration = Duration::from_millis(200);

/// Sends captures to a store from a background thread. The queue is bounded
/// by count and bytes. A full queue or a failed upload drops the capture and
/// counts it, so the app never waits.
pub struct Uploader {
    sender: SyncSender<(String, Vec<u8>)>,
    queued_bytes: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    uploaded: Arc<AtomicU64>,
}

impl Uploader {
    pub fn start(store: Store, panic_in_thread: bool) -> Uploader {
        let (sender, receiver) = sync_channel(UPLOAD_CAPTURES);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let uploaded = Arc::new(AtomicU64::new(0));
        let worker = Worker {
            store,
            receiver,
            queued_bytes: Arc::clone(&queued_bytes),
            dropped: Arc::clone(&dropped),
            uploaded: Arc::clone(&uploaded),
            panic_in_thread,
        };
        let spawned = std::thread::Builder::new()
            .name("reproit-upload".into())
            .spawn(move || worker.run());
        if spawned.is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        Uploader {
            sender,
            queued_bytes,
            dropped,
            uploaded,
        }
    }

    /// Queues one capture. Returns false when it was dropped.
    pub fn submit(&self, key: String, bytes: Vec<u8>) -> bool {
        let size = bytes.len();
        let previous = self.queued_bytes.fetch_add(size, Ordering::SeqCst);
        if previous + size > UPLOAD_BYTES {
            self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match self.sender.try_send((key, bytes)) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn uploaded(&self) -> u64 {
        self.uploaded.load(Ordering::Relaxed)
    }
}

struct Worker {
    store: Store,
    receiver: Receiver<(String, Vec<u8>)>,
    queued_bytes: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    uploaded: Arc<AtomicU64>,
    panic_in_thread: bool,
}

impl Worker {
    fn run(self) {
        while let Ok((key, bytes)) = self.receiver.recv() {
            assert!(!self.panic_in_thread, "injected fault: sink");
            let mut delay = RETRY_BASE;
            let mut sent = false;
            for attempt in 0..=UPLOAD_RETRIES {
                if attempt > 0 {
                    std::thread::sleep(delay);
                    delay *= 2;
                }
                if self.store.put(&key, &bytes).is_ok() {
                    sent = true;
                    break;
                }
            }
            self.queued_bytes.fetch_sub(bytes.len(), Ordering::SeqCst);
            let counter = if sent { &self.uploaded } else { &self.dropped };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploader_writes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = Uploader::start(Store::Local(dir.path().to_path_buf()), false);
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        for _ in 0..200 {
            if uploader.uploaded() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(uploader.uploaded(), 1);
        assert!(dir.path().join("captures/b.json").exists());
    }

    #[test]
    fn uploader_drops_above_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = Uploader::start(Store::Local(dir.path().to_path_buf()), false);
        assert!(!uploader.submit("captures/big.json".into(), vec![0; UPLOAD_BYTES + 1]));
        assert_eq!(uploader.dropped(), 1);
    }

}
