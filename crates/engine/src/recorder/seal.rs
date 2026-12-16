//! The one place that turns an ended op into a capture. A failure, a sampled success, and a
//! tail-flushed success all pass through it, so that they get the same dedup, queue check, boot,
//! support, and size validation.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use reproit_record::{Capture, CaptureId, CaptureStatus, FORMAT, Kind, Origin, RecordError};

use super::tail::Held;
use super::{MAX_PENDING_WRITES, QUEUE_FULL, Recorder};

impl Recorder {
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
            outcome,
            effects,
            boot: Vec::new(),
            support: Vec::new(),
            ticks,
            trace_id: link.trace,
            parent_op_id: link.parent,
            service: self.service.get().cloned(),
            origin: Origin::Recorded,
            kind: if failure { Kind::Failure } else { Kind::Success },
            answers: BTreeMap::new(),
            name: None,
        };
        // The dedup looks before boot and support are copied, so a storm copies nothing.
        if failure && self.shared.dedup.get().is_some_and(|d| !d.admit(&capture, Instant::now())) {
            self.count(|s| s.suppressed_duplicates += 1);
            return None;
        }
        // A sink that is behind would drop the capture anyway, so do not copy boot and support.
        if self.shared.pending.load(Ordering::Acquire) >= MAX_PENDING_WRITES {
            let shape = self.shared.shape(&capture);
            self.drop_unsaved(shape, &capture.id, QUEUE_FULL);
            return None;
        }
        {
            let state = self.state();
            capture.boot.clone_from(&state.boot);
            capture.support = state.support.values().cloned().collect();
        }
        match capture.validate(self.limits) {
            Ok(()) => return Some(capture),
            Err(RecordError::TooLarge { .. }) => self.count(|s| s.dropped_too_large += 1),
            // The shim sent a request or ticks that no capture may hold.
            Err(_) => {
                let shape = self.shared.shape(&capture);
                self.drop_unsaved(shape, &capture.id, "the shim sent a value no capture may hold");
                return None;
            }
        }
        self.shared.unwritten(self.shared.shape(&capture));
        None
    }
}
