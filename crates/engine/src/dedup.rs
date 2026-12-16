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

/// The path of a request target, without the query.
pub(crate) fn path_of(target: &str) -> &str {
    target.split('?').next().unwrap_or_default()
}

/// The route of a request target: the path without the query, with each ID segment replaced by
/// `:id`. An ID is an integer, a UUID, or a run of 16 or more hex digits or of letters and
/// digits that holds a digit. `/orders/12/items/9` and `/orders/13/items/8` share one route.
/// Without this, a storm over many IDs would never repeat a shape.
#[must_use]
pub fn route_shape(target: &str) -> String {
    path_of(target)
        .split('/')
        .map(|seg| if is_id(seg) { ":id" } else { seg })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_id(seg: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let integer = !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit());
    let uuid = seg.len() == 36 && seg.split('-').map(str::len).eq([8, 4, 4, 4, 12]);
    let uuid = uuid && seg.split('-').all(hex);
    let alnum = seg.bytes().all(|b| b.is_ascii_alphanumeric());
    let long = seg.len() >= 16 && (hex(seg) || (alnum && seg.bytes().any(|b| b.is_ascii_digit())));
    integer || uuid || long
}

/// Lets one failure per shape through in each cooldown. The shape is the method, the normalized
/// route (see [`route_shape`]), the status, the error kind, and the `captureNow` reason. The error
/// message and the trace ID are left out. Messages often hold IDs that change per request, and
/// a traced service sees a new trace ID on every request, which would defeat the storm check.
/// Shapes are kept as keyed hashes, so a long reason costs 8 bytes and the memory stays bounded.
pub struct Dedup {
    cooldown: Duration,
    hasher: RandomState,
    seen: Mutex<HashMap<u64, Instant>>,
}

impl Dedup {
    /// A zero `cooldown` lets every failure through.
    #[must_use]
    pub fn new(cooldown: Duration) -> Self {
        Self { cooldown, hasher: RandomState::new(), seen: Mutex::default() }
    }

    /// The keyed hash of the failure shape of `capture`.
    #[must_use]
    pub fn shape(&self, capture: &Capture) -> u64 {
        let (request, outcome) = (&capture.request, &capture.outcome);
        let path = route_shape(&request.target);
        let kind = outcome.error.as_ref().map(|e| e.kind.as_str());
        let reason = outcome.capture_reason.as_deref();
        self.hasher.hash_one((&request.method, &path, outcome.status, kind, reason))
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
