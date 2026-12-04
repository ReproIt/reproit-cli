//! Virtual timers: in replay a timer fires at once, and pending timers fire in
//! their recorded order (the position the matcher returned).

use std::collections::BTreeMap;

use reproit_record::OperationId;

/// Pending timers by operation and recorded position.
pub struct VirtualTimers<T>(BTreeMap<(OperationId, u32), T>);

impl<T> Default for VirtualTimers<T> {
    fn default() -> VirtualTimers<T> {
        VirtualTimers(BTreeMap::new())
    }
}

impl<T> VirtualTimers<T> {
    pub fn push(&mut self, operation: OperationId, recorded_seq: u32, timer: T) {
        self.0.insert((operation, recorded_seq), timer);
    }

    /// The pending timer that fired first when recorded.
    pub fn pop_next(&mut self) -> Option<T> {
        self.0.pop_first().map(|(_, timer)| timer)
    }
}

#[cfg(test)]
impl<T> VirtualTimers<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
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
