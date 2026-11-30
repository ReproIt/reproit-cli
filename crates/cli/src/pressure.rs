//! Memory pressure episodes for `reproit run`. One starts when cgroup
//! memory use reaches the threshold, and the next can start only after use
//! falls below it again.

use reproit_record::limits::MEMORY_PRESSURE_PERCENT;

/// next can start only after use falls below it again.
pub struct Pressure {
    limit_bytes: u64,
    above: bool,
    pub peak_bytes: u64,
}

impl Pressure {
    pub fn new(limit_bytes: u64) -> Pressure {
        Pressure {
            limit_bytes,
            above: false,
            peak_bytes: 0,
        }
    }

    /// Records one reading. True when it starts a new episode.
    pub fn observe(&mut self, current_bytes: u64) -> bool {
        self.peak_bytes = self.peak_bytes.max(current_bytes);
        let reached = u128::from(current_bytes) * 100
            >= u128::from(self.limit_bytes) * u128::from(MEMORY_PRESSURE_PERCENT);
        let starts = reached && !self.above;
        self.above = reached;
        starts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_starts_at_exactly_ninety_percent() {
        assert_eq!(MEMORY_PRESSURE_PERCENT, 90);
        let mut pressure = Pressure::new(1_000);
        assert!(!pressure.observe(899));
        assert!(pressure.observe(900));
        assert_eq!(pressure.peak_bytes, 900);
    }

    #[test]
    fn pressure_reports_once_per_episode() {
        let mut pressure = Pressure::new(1_000);
        assert!(pressure.observe(950));
        assert!(!pressure.observe(999));
        assert!(!pressure.observe(900));
        assert!(!pressure.observe(899));
        assert!(pressure.observe(901));
        assert_eq!(pressure.peak_bytes, 999);
    }

    #[test]
    fn pressure_at_the_largest_limit_does_not_overflow() {
        let mut pressure = Pressure::new(u64::MAX);
        assert!(!pressure.observe(u64::MAX / 10 * 8));
        assert!(pressure.observe(u64::MAX));
    }
}
