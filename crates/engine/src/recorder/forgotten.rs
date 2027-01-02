//! A bounded set of op IDs that the engine no longer keeps calls for: ops that ended, or ops whose
//! early calls it gave up.

use std::collections::{HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};

use reproit_record::OpId;

/// About 1 MiB. An op ID is new for each request, so this covers the late calls of the last ops.
const MAX_OPS: usize = 65_536;

/// A hash of each op ID, not the ID, to keep memory small. Two IDs with the same hash can only
/// make the engine drop calls, never give them to another op.
#[derive(Default)]
pub(super) struct Forgotten {
    hasher: RandomState,
    set: HashSet<u64>,
    order: VecDeque<u64>,
}

impl Forgotten {
    pub fn insert(&mut self, op: &OpId) {
        let hash = self.hasher.hash_one(op);
        if !self.set.insert(hash) {
            return;
        }
        self.order.push_back(hash);
        if self.order.len() > MAX_OPS
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
    }

    pub fn contains(&self, op: &OpId) -> bool {
        self.set.contains(&self.hasher.hash_one(op))
    }
}
