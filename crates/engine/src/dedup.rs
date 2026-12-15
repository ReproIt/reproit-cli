//! One shared cooldown per failure shape, for capture writes and for failure notices, so that
//! an outage storm costs one capture and one notice per shape and not one per request.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::Capture;

/// Failure shapes that the dedup remembers. Past this, expired shapes are pruned first.
const MAX_SHAPES: usize = 10_000;

/// Lets one failure per shape through in each cooldown. The shape is the method, the path
/// without the query, the status, the error kind, and the `captureNow` reason. The error
/// message is left out, because it often holds IDs that change per request. Shapes are kept as
/// keyed hashes, so a long reason costs 8 bytes and the memory stays bounded. The trace ID is in
/// the shape too, so every service of a traced request keeps its capture and the trace replays.
pub struct Dedup {
    cooldown: Duration,
    hasher: RandomState,
    seen: Mutex<HashMap<u64, Instant>>,
    traced: bool,
}

impl Dedup {
    /// A zero `cooldown` lets every failure through.
    #[must_use]
    pub fn new(cooldown: Duration) -> Self {
        Self { cooldown, hasher: RandomState::new(), seen: Mutex::default(), traced: true }
    }

    /// One failure per shape across all traces, so that a traced storm sends one notice.
    #[must_use]
    pub fn across_traces(self) -> Self {
        Self { traced: false, ..self }
    }

    /// The keyed hash of the failure shape of `capture`.
    #[must_use]
    pub fn shape(&self, capture: &Capture) -> u64 {
        let (request, outcome) = (&capture.request, &capture.outcome);
        let path = request.target.split('?').next().unwrap_or_default();
        let kind = outcome.error.as_ref().map(|e| e.kind.as_str());
        let reason = outcome.capture_reason.as_deref();
        let trace = capture.trace_id.as_ref().filter(|_| self.traced);
        self.hasher.hash_one((&request.method, path, outcome.status, kind, reason, trace))
    }

    /// True when `capture` may go through at `now`. A true answer starts the cooldown.
    pub fn admit(&self, capture: &Capture, now: Instant) -> bool {
        if self.cooldown.is_zero() {
            return true;
        }
        let shape = self.shape(capture);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let live = |at: &Instant| now.saturating_duration_since(*at) < self.cooldown;
        if seen.get(&shape).is_some_and(live) {
            return false;
        }
        if seen.len() >= MAX_SHAPES {
            seen.retain(|_, at| live(at));
        }
        // With the map still full the failure goes through untracked: a lost one costs more.
        if seen.len() < MAX_SHAPES {
            seen.insert(shape, now);
        }
        true
    }

    /// Ends the cooldown of `shape`, after an admitted capture was not written, so that the
    /// next failure of that shape is captured.
    pub fn forget(&self, shape: u64) {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner).remove(&shape);
    }
}
