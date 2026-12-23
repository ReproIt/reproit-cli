//! Captures in a sink: one sealed object `<capture id>.cap` per capture. Record stats go next
//! to them, sealed with the same key, as `stats-<source>.json.sealed`. That name does not end
//! in `.cap`, so no capture list shows it.

use std::sync::atomic::{AtomicU64, Ordering};

use reproit_record::{Capture, CaptureId, Kind, TraceId};

use crate::sink::{flush_signals, prune, signal_flush};
use crate::{Cipher, EngineError, RecordStats, Sink};

pub struct Store {
    sink: Sink,
    cipher: Cipher,
    max_bytes: u64,
    evicted: AtomicU64,
    prune_errors: AtomicU64,
}

fn object_name(id: &CaptureId) -> String {
    format!("{id}.cap")
}

/// Decrypts and checks one stored capture.
pub(crate) fn open_capture(
    cipher: &Cipher,
    sealed: &[u8],
    id: &CaptureId,
) -> Result<Capture, EngineError> {
    let plain = cipher.open(sealed).map_err(|err| err.for_capture(id.as_str()))?;
    let capture = Capture::from_json(&plain)?;
    // A renamed object must not pass as another capture.
    if capture.id != *id {
        return Err(EngineError::NotFound(id.to_string()));
    }
    Ok(capture)
}

impl Store {
    #[must_use]
    pub fn new(sink: Sink, cipher: Cipher) -> Self {
        let (evicted, prune_errors) = (AtomicU64::new(0), AtomicU64::new(0));
        Self { sink, cipher, max_bytes: u64::MAX, evicted, prune_errors }
    }

    /// After each write, deletes the oldest files of the local folder down to `max_bytes`.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// A short name of the sink for messages.
    #[must_use]
    pub fn sink_label(&self) -> &'static str {
        match &self.sink {
            Sink::Local { .. } => "the local folder",
            Sink::S3(_) => "the S3 bucket",
            Sink::Cloud(_) => "Repro It Cloud",
        }
    }

    pub fn evicted(&self) -> u64 {
        self.evicted.load(Ordering::Relaxed)
    }

    /// Quota prunes that failed. The object they followed was still written.
    pub fn prune_errors(&self) -> u64 {
        self.prune_errors.load(Ordering::Relaxed)
    }

    /// Prunes after a write. The object is safe by now, so a failed prune only leaves the folder
    /// over its quota. It prints once, then only counts, and never fails the write.
    async fn enforce(&self, keep: &str) {
        let dir = match &self.sink {
            Sink::Local { dir } => dir,
            Sink::Cloud(cloud) => cloud.cache(),
            Sink::S3(_) => return,
        };
        if let Err(err) = prune(dir, keep, self.max_bytes, &self.evicted).await
            && self.prune_errors.fetch_add(1, Ordering::Relaxed) == 0
        {
            let label = self.sink_label();
            eprintln!(
                "reproit: could not prune {label} to its quota: {err} (later ones only count)"
            );
        }
    }

    /// # Errors
    /// The capture is not valid, or the sink write failed.
    pub async fn save(&self, capture: &Capture) -> Result<(), EngineError> {
        let sealed = self.cipher.seal(&capture.to_json()?);
        let name = object_name(&capture.id);
        let saved = match &self.sink {
            Sink::Cloud(cloud) => cloud.save(capture, sealed).await,
            sink => sink.put(&name, sealed).await,
        };
        // A failed Cloud upload still leaves the cached copy, which counts against the quota.
        self.enforce(&name).await;
        saved?;
        // The capture is safe by now, so a marker that cannot be written costs only the flush.
        if let (Sink::Local { dir }, Kind::Failure, Some(trace)) =
            (&self.sink, capture.kind, &capture.trace_id)
        {
            let _ = signal_flush(dir, trace).await;
        }
        Ok(())
    }

    /// True when the sink keeps a copy on this host that [`Store::save_cached`] can write.
    #[must_use]
    pub fn has_local_cache(&self) -> bool {
        matches!(self.sink, Sink::Cloud(_))
    }

    /// Writes the capture to the local Cloud cache only, with no upload. A later
    /// [`Store::retry_uploads`] sends it.
    ///
    /// # Errors
    /// The sink has no local cache, the capture is not valid, or the cache write failed.
    pub async fn save_cached(&self, capture: &Capture) -> Result<(), EngineError> {
        let Sink::Cloud(cloud) = &self.sink else {
            return Err(EngineError::Dropped("the sink has no local cache"));
        };
        let name = object_name(&capture.id);
        cloud.keep_pending(&capture.id, &self.cipher.seal(&capture.to_json()?)).await?;
        self.enforce(&name).await;
        Ok(())
    }

    /// Uploads the cached captures that Cloud never took, oldest first, and returns how many
    /// went. A sink other than Cloud has none.
    ///
    /// # Errors
    /// The cache cannot be read, or Cloud fails in a way that would fail every upload. The
    /// captures that are left stay marked for the next call.
    pub async fn retry_uploads(&self) -> Result<usize, EngineError> {
        match &self.sink {
            Sink::Cloud(cloud) => cloud.retry_uploads(&self.cipher).await,
            Sink::Local { .. } | Sink::S3(_) => Ok(0),
        }
    }

    /// The traces that another service asked this service to flush, and the sink clock to pass
    /// as `since_ms` next time. A local folder answers with its live markers, so every caller
    /// remembers the IDs it flushed. S3 has no signal and answers with none. Only Cloud waits:
    /// with no new IDs it holds the request up to `wait`.
    ///
    /// # Errors
    /// The folder or Cloud cannot be read.
    pub async fn trace_flushes(
        &self,
        since_ms: u64,
        wait: std::time::Duration,
    ) -> Result<(u64, Vec<TraceId>), EngineError> {
        match &self.sink {
            Sink::Local { dir } => Ok((crate::now_ms(), flush_signals(dir).await?)),
            Sink::Cloud(cloud) => cloud.cloud().trace_flushes(since_ms, wait).await,
            Sink::S3(_) => Ok((crate::now_ms(), Vec::new())),
        }
    }

    /// # Errors
    /// The capture does not exist, the key is wrong, or the capture is not valid.
    pub async fn load(&self, id: &CaptureId) -> Result<Capture, EngineError> {
        let name = object_name(id);
        let Sink::Cloud(cloud) = &self.sink else {
            return open_capture(&self.cipher, &self.sink.get(&name).await?, id);
        };
        let loaded = cloud.load(id, &self.cipher).await;
        self.enforce(&name).await; // a cache miss downloaded the blob
        loaded
    }

    /// The IDs of all stored captures, sorted (oldest first). Other objects are skipped.
    ///
    /// # Errors
    /// The listing failed.
    pub async fn list(&self) -> Result<Vec<CaptureId>, EngineError> {
        let names = self.sink.list("cap").await?;
        Ok(names
            .iter()
            .filter_map(|n| n.strip_suffix(".cap"))
            .filter_map(|id| CaptureId::try_from(id.to_owned()).ok())
            .collect())
    }

    /// # Errors
    /// The capture does not exist, or the delete failed.
    pub async fn remove(&self, id: &CaptureId) -> Result<(), EngineError> {
        self.sink.delete(&object_name(id)).await
    }

    /// Writes the stats of one record process. A later write from the same source replaces it.
    /// # Errors
    /// The source is not a plain name, or the sink write failed.
    pub async fn save_stats(&self, source: &str, stats: &RecordStats) -> Result<(), EngineError> {
        let json = serde_json::to_vec(stats).map_err(|e| EngineError::Transport(e.to_string()))?;
        let name = format!("stats-{source}.json.sealed");
        self.sink.put(&name, self.cipher.seal(&json)).await?;
        self.enforce(&name).await;
        Ok(())
    }

    /// The ambiguity counts of all record processes, summed. A bad object counts as zero, so
    /// that it cannot hide the captures.
    /// # Errors
    /// The listing failed.
    pub async fn load_stats(&self) -> Result<RecordStats, EngineError> {
        let mut sum = RecordStats::default();
        for name in self.sink.list("sealed").await?.iter().filter(|n| n.starts_with("stats-")) {
            let plain =
                self.sink.get(name).await.and_then(|sealed| Ok(self.cipher.open(&sealed)?));
            let stats = plain.ok().and_then(|j| serde_json::from_slice::<RecordStats>(&j).ok());
            let stats = stats.unwrap_or_default();
            sum.dropped_ambiguous += stats.dropped_ambiguous;
            for (protocol, n) in stats.ambiguous_by_protocol {
                *sum.ambiguous_by_protocol.entry(protocol).or_default() += n;
            }
        }
        Ok(sum)
    }
}
