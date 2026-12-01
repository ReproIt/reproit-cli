//! Memory: the journal mapping, the peak memory of this process, and the
//! cgroup v2 memory files on Linux. The operating system calls here are the
//! only unsafe code in the engine.

#![allow(unsafe_code)]

use std::fs::File;
use std::path::{Path, PathBuf};

use memmap2::MmapMut;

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

/// Replaces the file's ACL with one entry: full access for the user of this
/// process. The ACL is protected, so the directory's entries do not apply.
#[cfg(windows)]
pub fn owner_only(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GetTokenInformation,
        InitializeAcl, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    let failed = std::io::Error::last_os_error;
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
        let mut len = 0;
        let read = GetTokenInformation(
            token,
            TokenUser,
            user.as_mut_ptr().cast(),
            size,
            &raw mut len,
        );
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
        let null = std::ptr::null_mut();
        match SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            what,
            null,
            null,
            acl,
            std::ptr::null(),
        ) {
            0 => Ok(()),
            code => Err(std::io::Error::from_raw_os_error(
                i32::try_from(code).unwrap_or(-1),
            )),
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
pub struct Cgroup {
    dir: PathBuf,
}

impl Cgroup {
    /// The group of this process, from `/proc/self/cgroup` and the cgroup2
    /// mount in `/proc/self/mountinfo`. None off Linux or without cgroup v2.
    pub fn of_self() -> Option<Cgroup> {
        let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let dir = group_dir(&membership, &mounts)?;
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
