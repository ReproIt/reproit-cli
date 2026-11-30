//! Memory: the journal mapping, the peak memory of this process, and the
//! cgroup v2 memory files on Linux. The operating system calls here are the
//! only unsafe code in the engine.

#![allow(unsafe_code)]

use std::fs::File;
use std::path::{Path, PathBuf};

use memmap2::MmapMut;

/// Maps a journal file for writing.
pub fn map(file: &File) -> std::io::Result<MmapMut> {
    // SAFETY: the file is created and locked by this process, and no other
    // process changes it while the lock is held. Readers only read it.
    unsafe { MmapMut::map_mut(file) }
}

/// The peak resident memory of this process.
#[cfg(unix)]
pub fn peak_bytes() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes one `rusage` into the given pointer.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let max = u64::try_from(usage.ru_maxrss).ok()?;
    // Linux gives KiB, macOS gives bytes.
    Some(if cfg!(target_os = "macos") {
        max
    } else {
        max * 1024
    })
}

/// The peak working set of this process.
#[cfg(windows)]
pub fn peak_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?;
    // SAFETY: the struct is plain data and `cb` holds its size.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = size;
        if GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, size) == 0 {
            return None;
        }
        u64::try_from(counters.PeakWorkingSetSize).ok()
    }
}

#[cfg(not(any(unix, windows)))]
pub fn peak_bytes() -> Option<u64> {
    None
}

/// The cgroup v2 directory of a process, with its memory files.
#[derive(Clone, Debug)]
pub struct Cgroup {
    dir: PathBuf,
}

impl Cgroup {
    /// The cgroup of this process: the `0::` line of `/proc/self/cgroup`
    /// under `/sys/fs/cgroup`. None off Linux or without cgroup v2.
    pub fn of_self() -> Option<Cgroup> {
        let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
        let dir = Path::new("/sys/fs/cgroup").join(path.trim().trim_start_matches('/'));
        // In a container with its own cgroup namespace, the path is `/`.
        dir.join("memory.current")
            .is_file()
            .then_some(Cgroup { dir })
    }

    pub fn at(dir: &Path) -> Cgroup {
        Cgroup {
            dir: dir.to_path_buf(),
        }
    }

    /// `memory.max`. None when it is `max` (no limit) or cannot be read.
    pub fn limit_bytes(&self) -> Option<u64> {
        self.number("memory.max")
    }

    pub fn current_bytes(&self) -> Option<u64> {
        self.number("memory.current")
    }

    /// `memory.peak`, when the kernel has it.
    pub fn peak_bytes(&self) -> Option<u64> {
        self.number("memory.peak")
    }

    /// The `oom_kill` count in `memory.events`.
    pub fn oom_kills(&self) -> Option<u64> {
        let text = std::fs::read_to_string(self.dir.join("memory.events")).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("oom_kill "))?
            .trim()
            .parse()
            .ok()
    }

    fn number(&self, file: &str) -> Option<u64> {
        let text = std::fs::read_to_string(self.dir.join(file)).ok()?;
        text.trim().parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_memory_is_known() {
        let peak = peak_bytes().unwrap();
        assert!(peak > 1024 * 1024, "peak {peak}");
    }

    #[test]
    fn cgroup_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup = Cgroup::at(dir.path());
        assert_eq!(cgroup.limit_bytes(), None);
        std::fs::write(dir.path().join("memory.max"), "max\n").unwrap();
        assert_eq!(cgroup.limit_bytes(), None);
        std::fs::write(dir.path().join("memory.max"), "268435456\n").unwrap();
        std::fs::write(dir.path().join("memory.current"), "1000\n").unwrap();
        std::fs::write(
            dir.path().join("memory.events"),
            "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\n",
        )
        .unwrap();
        assert_eq!(cgroup.limit_bytes(), Some(268_435_456));
        assert_eq!(cgroup.current_bytes(), Some(1000));
        assert_eq!(cgroup.oom_kills(), Some(1));
    }
}
