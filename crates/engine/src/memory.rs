//! Memory: the journal mapping, the peak memory of this process, and the
//! cgroup v2 memory files on Linux with their pressure episodes. The
//! operating system calls here are the only unsafe code in the engine.

#![allow(unsafe_code)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use memmap2::MmapMut;
use reproit_record::limits::MEMORY_PRESSURE_PERCENT;

use crate::journal::Memory;

/// Each read of `memory.current` makes the kernel flush per-CPU counters,
/// about 150 us of CPU on a 20-core host. Every 50 ms costs about 0.35%
/// of one core and still sees growth of 1 GiB/s within 50 MiB.
pub const MEMORY_POLL: Duration = Duration::from_millis(50);

pub fn map(file: &File) -> std::io::Result<MmapMut> {
    // SAFETY: the file is created and locked by this process, and no other
    // process changes it while the lock is held. Readers only read it.
    unsafe { MmapMut::map_mut(file) }
}

pub fn map_read(file: &File) -> std::io::Result<memmap2::Mmap> {
    // SAFETY: a reader holds the lock of an ended journal, or reads a live
    // one that its writer only appends to. A torn record is rejected.
    unsafe { memmap2::Mmap::map(file) }
}

/// Sets the file's length to `bytes` with its disk blocks allocated. A write
/// through a mapping to a page with no block raises `SIGBUS` on a full disk,
/// which kills the app. Allocation instead fails here, where it can be handled.
#[cfg(target_os = "linux")]
pub fn allocate(file: &File, bytes: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let len = libc::off_t::try_from(bytes).map_err(std::io::Error::other)?;
    // SAFETY: a plain call on a descriptor that `file` keeps open.
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) } {
        0 => Ok(()),
        // musl does not write blocks itself when the file system has no
        // fallocate (NFS v3): the file stays sparse, as before.
        libc::EOPNOTSUPP => file.set_len(bytes),
        code => Err(std::io::Error::from_raw_os_error(code)),
    }
}

#[cfg(target_os = "macos")]
pub fn allocate(file: &File, bytes: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: libc::off_t::try_from(bytes).map_err(std::io::Error::other)?,
        fst_bytesalloc: 0,
    };
    // SAFETY: `F_PREALLOCATE` reads and writes one `fstore_t`.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut store) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    file.set_len(bytes)
}

/// NTFS allocates the whole length of a file that is not sparse.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn allocate(file: &File, bytes: u64) -> std::io::Result<()> {
    file.set_len(bytes)
}

/// Replaces the file's ACL with one entry: full access for the user of this
/// process. The ACL is protected, so the directory's entries do not apply.
#[cfg(windows)]
pub fn owner_only(file: &File) -> std::io::Result<()> {
    use std::io::Error;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GetTokenInformation,
        InitializeAcl, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    let failed = Error::last_os_error;
    // u64 words keep both buffers aligned for the structs Windows writes.
    let (mut user, mut acl) = ([0_u64; 64], [0_u64; 64]);
    let size = u32::try_from(std::mem::size_of_val(&user)).unwrap_or(0);
    // SAFETY: each call gets a buffer of the size it is told, the token handle
    // is closed once, and the SID stays in `user` while the ACL is built.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
            return Err(failed());
        }
        let (mut len, buffer) = (0, user.as_mut_ptr().cast());
        let read = GetTokenInformation(token, TokenUser, buffer, size, &raw mut len);
        CloseHandle(token);
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let acl = acl.as_mut_ptr().cast::<ACL>();
        if read == 0
            || InitializeAcl(acl, size, ACL_REVISION) == 0
            || AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
        {
            return Err(failed());
        }
        let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let handle = file.as_raw_handle() as HANDLE;
        let (null, none) = (std::ptr::null_mut(), std::ptr::null());
        match SetSecurityInfo(handle, SE_FILE_OBJECT, what, null, null, acl, none) {
            0 => Ok(()),
            code => Err(Error::from_raw_os_error(i32::try_from(code).unwrap_or(-1))),
        }
    }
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
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    Some(max * unit)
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
pub struct Cgroup(PathBuf);

impl Cgroup {
    /// The group of this process, from `/proc/self/cgroup` and the cgroup2
    /// mount in `/proc/self/mountinfo`. None off Linux or without cgroup v2.
    pub fn of_self() -> Option<Cgroup> {
        let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let dir = group_dir(&membership, &mounts)?;
        dir.join("memory.current").is_file().then_some(Cgroup(dir))
    }

    pub fn at(dir: &Path) -> Cgroup {
        Cgroup(dir.to_path_buf())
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
        let text = std::fs::read_to_string(self.0.join("memory.events")).ok()?;
        let count = text.lines().find_map(|l| l.strip_prefix("oom_kill "))?;
        count.trim().parse().ok()
    }

    fn number(&self, file: &str) -> Option<u64> {
        let text = std::fs::read_to_string(self.0.join(file)).ok()?;
        text.trim().parse().ok()
    }
}

/// The group directory: the cgroup2 mount point joined with the group path
/// relative to the mount root. `/sys/fs/cgroup` when no mount is listed.
fn group_dir(membership: &str, mounts: &str) -> Option<PathBuf> {
    // The mount root and mount point of a cgroup2 line in `mountinfo`.
    fn cgroup2(line: &str) -> Option<(&str, &str)> {
        let (fields, rest) = line.split_once(" - ")?;
        (rest.split(' ').next()? == "cgroup2").then_some(())?;
        let mut fields = fields.split(' ').skip(3);
        Some((fields.next()?, fields.next()?))
    }
    let group = membership.lines().find_map(|l| l.strip_prefix("0::"))?;
    let mount = mounts.lines().find_map(cgroup2);
    let (root, mount_point) = mount.unwrap_or(("/", "/sys/fs/cgroup"));
    let relative = group.strip_prefix(root).unwrap_or(group);
    Some(Path::new(mount_point).join(relative.trim_start_matches('/')))
}

/// Memory pressure episodes. One starts when cgroup memory use reaches the
/// threshold, and the next can start only after use falls below it again.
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

/// Reads memory use every `MEMORY_POLL` until `wait` gives a value, which it
/// returns. `wait` waits at most the interval it gets. `on_pressure` runs
/// once per pressure episode. `reproit run` and the SDKs both watch here.
pub fn watch<T>(
    group: &Cgroup,
    pressure: &mut Pressure,
    mut wait: impl FnMut(Duration) -> Option<T>,
    mut on_pressure: impl FnMut(Memory),
) -> T {
    loop {
        if let Some(ended) = wait(MEMORY_POLL) {
            return ended;
        }
        let current = group.current_bytes();
        if current.is_some_and(|bytes| pressure.observe(bytes)) {
            on_pressure(Memory {
                limit_bytes: group.limit_bytes(),
                peak_bytes: Some(pressure.peak_bytes),
            });
        }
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

    #[test]
    fn peak_memory_is_known() {
        let peak = peak_bytes().unwrap();
        assert!(peak > 1024 * 1024, "peak {peak}");
    }

    #[cfg(unix)]
    #[test]
    fn allocated_files_have_their_blocks() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allocated");
        let mut options = File::options();
        let file = options
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        let bytes = 8 << 20;
        allocate(&file, bytes).unwrap();
        let metadata = file.metadata().unwrap();
        assert_eq!(metadata.len(), bytes);
        assert!(
            metadata.blocks() * 512 >= bytes,
            "{} blocks",
            metadata.blocks()
        );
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
