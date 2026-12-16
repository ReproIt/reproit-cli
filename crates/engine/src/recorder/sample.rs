//! Sampled success capture: at most one successful request per route in each cooldown is kept
//! with its response, so that `reproit check` can compare behavior and not only crashes. The
//! route is the normalized path of [`route_shape`], so `/orders/1` and `/orders/2` share one.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::{HttpRequest, Outcome, TraceLink};

use super::Recorder;
use crate::route_shape;

/// Keys that the sampler remembers. A sample takes two. A full map of live keys stops new
/// samples, so memory stays bounded.
const MAX_KEYS: usize = 10_000;

pub(super) struct Sampler {
    cooldown: Duration,
    hasher: RandomState,
    seen: Mutex<HashMap<u64, Instant>>,
}

impl Sampler {
    pub(super) fn new(cooldown: Duration) -> Self {
        Self { cooldown, hasher: RandomState::new(), seen: Mutex::default() }
    }

    /// True when the route has no sample in the window, so its response is worth buffering.
    pub(super) fn wants(&self, method: &str, route: &str) -> bool {
        let key = self.hasher.hash_one((method, route, None::<u16>));
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        !seen.get(&key).is_some_and(|at| self.live(*at, Instant::now()))
    }

    /// Takes the one sample of `(method, route, status)` in the window. Concurrent requests
    /// that all asked for a response race here, and only one wins.
    pub(super) fn claim(&self, method: &str, route: &str, status: u16) -> bool {
        let (route, full) = (
            self.hasher.hash_one((method, route, None::<u16>)),
            self.hasher.hash_one((method, route, Some(status))),
        );
        let now = Instant::now();
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.get(&full).is_some_and(|at| self.live(*at, now)) {
            return false;
        }
        if seen.len() + 2 > MAX_KEYS {
            seen.retain(|_, at| self.live(*at, now));
        }
        if seen.len() + 2 > MAX_KEYS {
            return false;
        }
        seen.extend([(route, now), (full, now)]);
        true
    }

    fn live(&self, at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(at) < self.cooldown
    }
}

impl Recorder {
    /// True when the shim should send the response of this request.
    pub(super) fn wants_response(&self, request: &HttpRequest, link: &TraceLink) -> bool {
        let sampler = self.sampler.get();
        let route = route_shape(&request.target);
        sampler.is_some_and(|s| s.wants(&request.method, &route)) || self.tail_wants(link)
    }

    /// True for the one 2xx response per route and status in each sampling window.
    pub(super) fn claim_sample(&self, request: &HttpRequest, outcome: &Outcome) -> bool {
        let kept = outcome.response.is_some() && (200..300).contains(&outcome.status);
        let route = route_shape(&request.target);
        let sampler = self.sampler.get();
        sampler.is_some_and(|s| kept && s.claim(&request.method, &route, outcome.status))
    }
}
