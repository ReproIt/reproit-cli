//! Which finished operations become uploaded captures.
//!
//! Every failure is captured, at most once per error identity per interval.
//! A success is captured only when its path (route, status, and the shapes
//! of its calls) is new in this process, and within a fixed budget per route
//! and status per interval. Every operation stays in the prefix buffer
//! either way.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

use reproit_record::limits::{FAILURE_INTERVAL, SUCCESS_BUDGET, SUCCESS_INTERVAL, SUCCESS_PATHS};

/// Keys tracked at once. When full, the oldest windows are forgotten, which
/// can only allow an extra capture, never block the app.
const TRACKED_KEYS: usize = 4_096;

#[derive(Default)]
pub struct Sampler {
    failures: HashMap<String, Instant>,
    /// When the window of a route and status started, and how much of its
    /// budget it used.
    successes: HashMap<(String, u16), (Instant, u32)>,
    /// Digests of the success paths already captured.
    paths: HashSet<u64>,
}

/// The digest of a success path. `shapes` holds the call shapes in order,
/// one per line (`Call::shape`).
pub fn path_digest(route: &str, status: u16, shapes: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (route, status, shapes).hash(&mut hasher);
    hasher.finish()
}

impl Sampler {
    /// True when a failure with this identity key may be captured now.
    pub fn allow_failure(&mut self, identity_key: &str, now: Instant) -> bool {
        if let Some(last) = self.failures.get(identity_key)
            && now.duration_since(*last) < FAILURE_INTERVAL
        {
            return false;
        }
        if self.failures.len() >= TRACKED_KEYS {
            self.failures
                .retain(|_, last| now.duration_since(*last) < FAILURE_INTERVAL);
        }
        self.failures.insert(identity_key.to_owned(), now);
        true
    }

    /// True when the success path is new and its route and status are within
    /// the budget. `path` is a `path_digest`.
    pub fn allow_success(&mut self, route: &str, status: u16, path: u64, now: Instant) -> bool {
        if self.paths.contains(&path) {
            return false;
        }
        if self.successes.len() >= TRACKED_KEYS {
            let recent = |started: &Instant| now.duration_since(*started) < SUCCESS_INTERVAL;
            self.successes.retain(|_, (started, _)| recent(started));
        }
        let key = (route.to_owned(), status);
        let (started, used) = self.successes.entry(key).or_insert((now, 0));
        if now.duration_since(*started) >= SUCCESS_INTERVAL {
            (*started, *used) = (now, 0);
        }
        if *used >= SUCCESS_BUDGET {
            return false;
        }
        *used += 1;
        if self.paths.len() >= SUCCESS_PATHS {
            self.paths.clear();
        }
        self.paths.insert(path);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
        let path = |n: u64| path_digest("GET /todos", 200, &n.to_string());
        for n in 0..u64::from(SUCCESS_BUDGET) {
            assert!(sampler.allow_success("GET /todos", 200, path(n), start));
        }
        assert!(!sampler.allow_success("GET /todos", 200, path(99), start));
        assert!(sampler.allow_success("GET /todos", 201, path(100), start));
        assert!(sampler.allow_success("GET /todos", 200, path(99), start + SUCCESS_INTERVAL));
    }

    #[test]
    fn a_repeated_path_is_captured_once_and_a_new_one_again() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        let list = path_digest("GET /todos", 200, "database SELECT 1");
        assert!(sampler.allow_success("GET /todos", 200, list, start));
        let later = start + SUCCESS_INTERVAL * 5;
        assert!(!sampler.allow_success("GET /todos", 200, list, later));
        let other = path_digest("GET /todos", 200, "database SELECT 1\ncache GET");
        assert!(sampler.allow_success("GET /todos", 200, other, later));
    }

    #[test]
    fn remembered_paths_stay_bounded() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        for index in 0..=SUCCESS_PATHS {
            let later = start + SUCCESS_INTERVAL * u32::try_from(index).unwrap();
            let path = path_digest("GET /x", 200, &index.to_string());
            assert!(sampler.allow_success("GET /x", 200, path, later));
            assert!(sampler.paths.len() <= SUCCESS_PATHS);
        }
        // The set was full at the last insert and was cleared first.
        assert_eq!(sampler.paths.len(), 1);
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
