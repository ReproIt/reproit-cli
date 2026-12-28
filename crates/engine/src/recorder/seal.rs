//! The one place that turns an ended op into a capture. A failure, a sampled success, and a
//! tail-flushed success all pass through it, so that they get the same dedup, queue check, boot,
//! support, and size validation.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use reproit_record::{Capture, CaptureId, CaptureStatus, FORMAT, Kind, Origin, RecordError};

use super::tail::Held;
use super::{QUEUE_FULL, Recorder};

impl Recorder {
    /// Names the service in every capture, so that `reproit trace` can show it.
    pub fn set_service(&self, name: String) {
        let _ = self.service.set(name);
    }

    /// Puts the backend variables that the app got in every capture, as
    /// [`Capture::backend_env`] describes. Only the first call counts.
    pub fn set_backend_env(&self, env: BTreeMap<String, String>) {
        let _ = self.backend_env.set(env);
    }

    /// Puts the timezone that the app runs in into every capture. Only the first call counts.
    pub fn set_timezone(&self, timezone: String) {
        let _ = self.timezone.set(timezone);
    }

    /// Puts the `PYTHONHASHSEED` of the app into every capture. Only the first call counts.
    pub fn set_python_hash_seed(&self, seed: u32) {
        let _ = self.python_hash_seed.set(seed);
    }

    /// The capture of `held`, or `None` when it is deduplicated, dropped, or too large.
    pub(super) fn seal(&self, held: Held, status: CaptureStatus) -> Option<Capture> {
        let Held { op, request, outcome, effects, ticks, link } = held;
        let failure = outcome.is_failure();
        let now = crate::now_ms();
        let mut random = [0u8; 4];
        crate::os_random(&mut random);
        let mut capture = Capture {
            format: FORMAT,
            id: CaptureId::new(now, u32::from_le_bytes(random)),
            recorded_at_ms: now,
            op_id: op,
            status,
            request,
            job: None,
            outcome,
            effects,
            boot: Vec::new(),
            support: Vec::new(),
            ticks,
            trace_id: link.trace,
            parent_op_id: link.parent,
            service: self.service.get().cloned(),
            backend_env: self.backend_env.get().cloned(),
            timezone: self.timezone.get().cloned(),
            python_hash_seed: self.python_hash_seed.get().copied(),
            kept_secrets: BTreeMap::new(),
            origin: Origin::Recorded,
            kind: if failure { Kind::Failure } else { Kind::Success },
            answers: BTreeMap::new(),
            name: None,
        };
        capture.split_job();
        // The dedup looks before boot and support are copied, so a storm copies nothing.
        if failure && self.shared.dedup.get().is_some_and(|d| !d.admit(&capture, Instant::now())) {
            self.count(|s| s.suppressed_duplicates += 1);
            return None;
        }
        // A sink that is behind would drop the capture anyway, so do not copy boot and support.
        if self.shared.pending.load(Ordering::Acquire) >= self.write_limit() {
            self.drop_unsaved(&capture, QUEUE_FULL);
            return None;
        }
        {
            let state = self.state();
            capture.boot.clone_from(&state.boot);
            capture.support = state.support_for(&capture.effects);
        }
        match capture.validate(self.limits) {
            Ok(()) => return Some(capture),
            // A success is only a sample, so it never counts as a drop.
            Err(RecordError::TooLarge { .. }) => {
                self.count(|s| s.dropped_too_large += u64::from(failure));
            }
            // The shim sent a request or ticks that no capture may hold.
            Err(_) => {
                self.drop_unsaved(&capture, "the shim sent a value no capture may hold");
                return None;
            }
        }
        self.shared.unwritten(self.shared.shape(&capture));
        None
    }
}
