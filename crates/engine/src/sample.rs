//! Which finished operations become uploaded captures.
//!
//! Every failure is captured, at most once per error identity per interval.
//! Successes are sampled per route and status with a fixed budget per
//! interval. Every operation stays in the prefix buffer either way.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reproit_record::limits::{FAILURE_INTERVAL, SUCCESS_BUDGET, SUCCESS_INTERVAL};

/// Keys tracked at once. When full, the oldest windows are forgotten, which
/// can only allow an extra capture, never block the app.
const TRACKED_KEYS: usize = 4_096;

pub struct Sampler {
    failure_interval: Duration,
    success_interval: Duration,
    success_budget: u32,
    failures: HashMap<String, Instant>,
    successes: HashMap<(String, u16), Window>,
}

struct Window {
    started: Instant,
    used: u32,
}

impl Default for Sampler {
    fn default() -> Sampler {
        Sampler::new(FAILURE_INTERVAL, SUCCESS_INTERVAL, SUCCESS_BUDGET)
    }
}

impl Sampler {
    pub fn new(failure_interval: Duration, success_interval: Duration, budget: u32) -> Sampler {
        Sampler {
            failure_interval,
            success_interval,
            success_budget: budget,
            failures: HashMap::new(),
            successes: HashMap::new(),
        }
    }

    /// True when a failure with this identity key may be captured now.
    pub fn allow_failure(&mut self, identity_key: &str, now: Instant) -> bool {
        if let Some(last) = self.failures.get(identity_key)
            && now.duration_since(*last) < self.failure_interval
        {
            return false;
        }
        if self.failures.len() >= TRACKED_KEYS {
            let interval = self.failure_interval;
            self.failures
                .retain(|_, last| now.duration_since(*last) < interval);
        }
        self.failures.insert(identity_key.to_owned(), now);
        true
    }

    /// True when a success on this route and status is within the budget.
    pub fn allow_success(&mut self, route: &str, status: u16, now: Instant) -> bool {
        if self.successes.len() >= TRACKED_KEYS {
            let interval = self.success_interval;
            self.successes
                .retain(|_, window| now.duration_since(window.started) < interval);
        }
        let window = self
            .successes
            .entry((route.to_owned(), status))
            .or_insert(Window {
                started: now,
                used: 0,
            });
        if now.duration_since(window.started) >= self.success_interval {
            *window = Window {
                started: now,
                used: 0,
            };
        }
        if window.used >= self.success_budget {
            return false;
        }
        window.used += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_failure_per_identity_per_interval() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        assert!(sampler.allow_failure("a", start));
        assert!(
            !sampler.allow_failure(
                "a",
                (start + FAILURE_INTERVAL)
                    .checked_sub(Duration::from_millis(1))
                    .unwrap()
            )
        );
        assert!(sampler.allow_failure("b", start));
        assert!(sampler.allow_failure("a", start + FAILURE_INTERVAL));
    }

    #[test]
    fn success_budget_holds_at_boundary_and_resets() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        for _ in 0..SUCCESS_BUDGET {
            assert!(sampler.allow_success("GET /todos", 200, start));
        }
        assert!(!sampler.allow_success("GET /todos", 200, start));
        assert!(sampler.allow_success("GET /todos", 201, start));
        assert!(sampler.allow_success("GET /todos", 200, start + SUCCESS_INTERVAL));
    }

    #[test]
    fn tracked_keys_stay_bounded() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        for index in 0..TRACKED_KEYS * 2 {
            let later = start + FAILURE_INTERVAL * u32::try_from(index).unwrap();
            sampler.allow_failure(&index.to_string(), later);
        }
        assert!(sampler.failures.len() <= TRACKED_KEYS);
    }
}
