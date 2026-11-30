//! Virtual timers. In replay a timer does not wait: it fires at once. When
//! several timers are pending at the same time, they fire in the order they
//! fired when recorded. The SDK pushes each pending timer with the recorded
//! position the matcher returned, and releases them with `pop_next`.

use std::collections::BTreeMap;

use reproit_record::OperationId;

pub struct VirtualTimers<T> {
    pending: BTreeMap<(OperationId, u32), T>,
}

impl<T> Default for VirtualTimers<T> {
    fn default() -> VirtualTimers<T> {
        VirtualTimers {
            pending: BTreeMap::new(),
        }
    }
}

impl<T> VirtualTimers<T> {
    /// Adds a pending timer at its recorded position in its operation.
    pub fn push(&mut self, operation: OperationId, recorded_seq: u32, timer: T) {
        self.pending.insert((operation, recorded_seq), timer);
    }

    /// The pending timer that fired first when recorded.
    pub fn pop_next(&mut self) -> Option<T> {
        self.pending.pop_first().map(|(_, timer)| timer)
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_fire_in_recorded_order() {
        let op = OperationId::try_from("h1".to_owned()).unwrap();
        let mut timers = VirtualTimers::default();
        timers.push(op.clone(), 7, "late");
        timers.push(op.clone(), 2, "early");
        timers.push(op, 4, "middle");
        let order: Vec<_> = std::iter::from_fn(|| timers.pop_next()).collect();
        assert_eq!(order, ["early", "middle", "late"]);
        assert!(timers.is_empty());
    }
}
