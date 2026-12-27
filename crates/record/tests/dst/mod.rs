//! Seeded property runs for the invariant suites of every crate. A suite includes this file with
//! `#[path]`. A seed fixes every choice of a case, so a failure repeats with one command.
//!
//! `REPROIT_DST_SEEDS=<n>` sets the number of seeds (default 500), and `REPROIT_DST_SEED=<seed>`
//! runs one seed only.

#![allow(dead_code)] // Each test binary uses a different part of this module.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

const DEFAULT_SEEDS: u64 = 500;
/// A run stops after this many failed seeds, which is enough to see if they share a cause.
const MAX_FAILURES: usize = 10;

/// `SplitMix64`: small, fast, and the same on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `end`, which must not be 0.
    pub fn below(&mut self, end: usize) -> usize {
        let end = u64::try_from(end).unwrap();
        usize::try_from(self.next_u64() % end).unwrap()
    }

    /// A number from `low` to `high`, both included.
    pub fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for at in (1..items.len()).rev() {
            items.swap(at, self.below(at + 1));
        }
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64().to_le_bytes()[0]).collect()
    }

    /// `len` characters of `alphabet`, which is ASCII.
    pub fn text(&mut self, alphabet: &str, len: usize) -> String {
        (0..len).map(|_| char::from(*self.pick(alphabet.as_bytes()))).collect()
    }
}

fn env_number(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    Some(value.parse().unwrap_or_else(|_| panic!("{name}={value} is not a whole number")))
}

/// Runs `case` for the seeds of this run on every core, and always for `regressions`, the seeds
/// that once found a bug. `test` is what selects the test: `-p <crate> --test <file> <name>`.
///
/// # Panics
/// When a seed fails, with the command that repeats it.
pub fn run(test: &str, regressions: &[u64], case: impl Fn(&mut Rng) + Sync) {
    if let Some(seed) = env_number("REPROIT_DST_SEED") {
        println!("REPROIT_DST_SEED={seed}");
        case(&mut Rng::new(seed));
        return;
    }
    let count = env_number("REPROIT_DST_SEEDS").unwrap_or(DEFAULT_SEEDS);
    assert!(count > 0, "REPROIT_DST_SEEDS must be 1 or more");
    let saved = u64::try_from(regressions.len()).unwrap();
    let (next, failed) = (AtomicU64::new(0), Mutex::new(Vec::new()));
    let work = || {
        while failed.lock().unwrap().len() < MAX_FAILURES {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if at >= saved + count {
                return;
            }
            let regression = usize::try_from(at).ok().and_then(|at| regressions.get(at));
            let seed = regression.copied().unwrap_or_else(|| at - saved);
            if catch_unwind(AssertUnwindSafe(|| case(&mut Rng::new(seed)))).is_err() {
                eprintln!("failed: REPROIT_DST_SEED={seed}");
                failed.lock().unwrap().push(seed);
            }
        }
    };
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().map_or(4, usize::from) {
            scope.spawn(work);
        }
    });
    let mut failed = failed.into_inner().unwrap();
    failed.sort_unstable();
    if let Some(first) = failed.first() {
        panic!("failed seeds {failed:?}. To repeat: REPROIT_DST_SEED={first} cargo test {test}");
    }
}
