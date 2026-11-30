//! Memory figures of this process's cgroup v2 group. On a host without
//! cgroup v2 (macOS, Windows, cgroup v1) nothing is found and every figure
//! is `None`.

use std::path::{Path, PathBuf};

use reproit_record::limits::MEMORY_PRESSURE_PERCENT;

/// The cgroup v2 group directory of a process.
pub struct Cgroup {
    dir: PathBuf,
}

impl Cgroup {
    /// The group of this process, from `/proc/self/cgroup` and the cgroup2
    /// mount in `/proc/self/mountinfo`.
    pub fn of_self() -> Option<Cgroup> {
        let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        Some(Cgroup::at(group_dir(&membership, &mounts)?))
    }

    /// The group in `dir`. Tests use a fake directory.
    pub fn at(dir: PathBuf) -> Cgroup {
        Cgroup { dir }
    }

    /// `memory.max`. `max` means no limit.
    pub fn limit(&self) -> Option<u64> {
        self.number("memory.max")
    }

    pub fn current(&self) -> Option<u64> {
        self.number("memory.current")
    }

    /// `memory.peak`, which kernels before 5.19 do not have.
    pub fn peak(&self) -> Option<u64> {
        self.number("memory.peak")
    }

    /// The `oom_kill` count in `memory.events`.
    pub fn oom_kills(&self) -> Option<u64> {
        let events = std::fs::read_to_string(self.dir.join("memory.events")).ok()?;
        events
            .lines()
            .find_map(|line| line.strip_prefix("oom_kill "))
            .and_then(|count| count.trim().parse().ok())
    }

    fn number(&self, file: &str) -> Option<u64> {
        let text = std::fs::read_to_string(self.dir.join(file)).ok()?;
        text.trim().parse().ok()
    }
}

/// The group directory: the cgroup2 mount point joined with the group path
/// relative to the mount root. `/sys/fs/cgroup` when no mount is listed.
fn group_dir(membership: &str, mounts: &str) -> Option<PathBuf> {
    let group = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let (root, mount_point) = mounts
        .lines()
        .find_map(|line| {
            let (fields, rest) = line.split_once(" - ")?;
            if rest.split(' ').next()? != "cgroup2" {
                return None;
            }
            let mut fields = fields.split(' ').skip(3);
            Some((fields.next()?, fields.next()?))
        })
        .unwrap_or(("/", "/sys/fs/cgroup"));
    let relative = group.strip_prefix(root).unwrap_or(group);
    Some(Path::new(mount_point).join(relative.trim_start_matches('/')))
}

/// Pressure episodes: one starts when use reaches the threshold, and the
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

    #[test]
    fn files_are_read_from_the_group_directory() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        write("memory.max", "max\n");
        write("memory.current", "4096\n");
        write("memory.events", "low 0\nhigh 0\nmax 3\noom 1\noom_kill 2\n");
        let group = Cgroup::at(dir.path().to_path_buf());
        assert_eq!(group.limit(), None);
        assert_eq!(group.current(), Some(4096));
        assert_eq!(group.oom_kills(), Some(2));
        assert_eq!(group.peak(), None);
        write("memory.max", "8192\n");
        assert_eq!(group.limit(), Some(8192));
    }

    #[test]
    fn missing_files_give_no_figures() {
        let group = Cgroup::at(PathBuf::from("/nonexistent/reproit-cgroup"));
        assert_eq!(group.limit(), None);
        assert_eq!(group.current(), None);
        assert_eq!(group.peak(), None);
        assert_eq!(group.oom_kills(), None);
    }

    #[test]
    fn group_dir_uses_the_cgroup2_mount() {
        let mounts = "30 23 0:26 / /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n";
        assert_eq!(
            group_dir("0::/system.slice/app.service\n", mounts),
            Some(PathBuf::from("/sys/fs/cgroup/system.slice/app.service"))
        );
        let nested = "1 0 0:26 /kubepods/pod1 /mnt/cg rw - cgroup2 none rw\n";
        assert_eq!(
            group_dir("0::/kubepods/pod1/app\n", nested),
            Some(PathBuf::from("/mnt/cg/app"))
        );
        assert_eq!(
            group_dir("0::/\n", ""),
            Some(PathBuf::from("/sys/fs/cgroup"))
        );
        assert_eq!(group_dir("1:memory:/x\n", mounts), None);
    }
}
