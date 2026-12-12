//! The journal mapping, peak memory, and cgroup v2 memory pressure. These OS
//! calls are the only unsafe code in the engine.

#![allow(unsafe_code)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use memmap2::MmapMut;
use reproit_record::limits::MEMORY_PRESSURE_PERCENT;

use crate::journal::Memory;

/// A read of `memory.current` costs about 150 us of CPU on a 20-core host.
/// Every 50 ms is about 0.35% of a core and sees 1 GiB/s within 50 MiB.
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

/// Sets the length with the disk blocks allocated: a mapped write to a page
/// with no block raises `SIGBUS` on a full disk, which kills the app.
#[cfg(target_os = "linux")]
pub fn allocate(file: &File, bytes: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let len = libc::off_t::try_from(bytes).map_err(std::io::Error::other)?;
    // SAFETY: a plain call on a descriptor that `file` keeps open.
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) } {
        0 => Ok(()),
        // No fallocate on the file system (NFS v3): the file stays sparse.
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

/// One protected ACL entry: full access for this process's user only.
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

#[cfg(unix)]
pub fn peak_bytes() -> Option<u64> {
    // SAFETY: `rusage` holds only integers, so zero bytes are a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `getrusage` writes one `rusage` into the given pointer.
    (unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } == 0).then_some(())?;
    let max = u64::try_from(usage.ru_maxrss).ok()?;
    // Linux gives KiB, macOS gives bytes.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    Some(max * unit)
}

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

/// A cgroup v2 directory to watch in place of the process's own, so that a
/// test can make memory pressure on any OS.
pub const ENV_CGROUP: &str = "REPROIT_MEMORY_CGROUP";

#[derive(Clone, Debug)]
pub struct Cgroup(pub(crate) PathBuf);

impl Cgroup {
    /// The directory in `REPROIT_MEMORY_CGROUP`, when it has `memory.current`.
    pub fn from_env() -> Option<Cgroup> {
        let dir = PathBuf::from(std::env::var_os(ENV_CGROUP)?);
        dir.join("memory.current").is_file().then_some(Cgroup(dir))
    }

    /// None off Linux or without cgroup v2.
    pub fn of_self() -> Option<Cgroup> {
        let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let dir = group_dir(&membership, &mounts)?;
        dir.join("memory.current").is_file().then_some(Cgroup(dir))
    }

    /// None when it is `max` (no limit).
    pub fn limit_bytes(&self) -> Option<u64> {
        self.number("memory.max")
    }

    pub fn current_bytes(&self) -> Option<u64> {
        self.number("memory.current")
    }

    fn number(&self, file: &str) -> Option<u64> {
        let text = std::fs::read_to_string(self.0.join(file)).ok()?;
        text.trim().parse().ok()
    }
}

/// The cgroup2 mount point (else `/sys/fs/cgroup`) joined with the group path below the mount root.
fn group_dir(membership: &str, mounts: &str) -> Option<PathBuf> {
    fn cgroup2(line: &str) -> Option<(&str, &str)> {
        let (fields, rest) = line.split_once(" - ")?;
        (rest.split(' ').next()? == "cgroup2").then_some(())?;
        let mut fields = fields.split(' ').skip(3);
        Some((fields.next()?, fields.next()?))
    }
    let group = membership.lines().find_map(|l| l.strip_prefix("0::"))?;
    let (root, mount_point) = (mounts.lines().find_map(cgroup2)).unwrap_or(("/", "/sys/fs/cgroup"));
    let relative = group.strip_prefix(root).unwrap_or(group);
    Some(Path::new(mount_point).join(relative.trim_start_matches('/')))
}

/// An episode starts when use reaches the threshold. The next starts only after use falls below it.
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

/// Replay of a crash capture: the recorded cgroup memory limit in bytes.
pub const ENV_REPLAY_LIMIT: &str = "REPROIT_REPLAY_MEMORY_LIMIT";

/// Replay mode: at the pressure threshold of the recorded limit, the SDK ends the app as
/// the kernel does, so the unchanged code crashes at the recorded point on any host (291).
pub fn watch_replay_limit() -> Result<(), String> {
    let Some(limit_bytes) = replay_limit(std::env::var_os(ENV_REPLAY_LIMIT))? else {
        return Ok(());
    };
    peak_bytes().ok_or("replay cannot read the peak memory to apply the recorded limit")?;
    eprintln!("reproit: replay applies the recorded memory limit of {limit_bytes} bytes");
    let watch = move || {
        let mut pressure = Pressure::new(limit_bytes);
        loop {
            std::thread::sleep(MEMORY_POLL);
            if (peak_bytes()).is_some_and(|bytes| pressure.observe(bytes)) {
                let peak = pressure.peak_bytes;
                eprintln!(
                    "reproit: memory pressure: peak memory {peak} bytes reached \
                     {MEMORY_PRESSURE_PERCENT}% of the recorded limit of {limit_bytes} bytes. \
                     Replay ends the app."
                );
                end_out_of_memory();
            }
        }
    };
    let thread = std::thread::Builder::new().name("reproit-memory".into());
    (thread.spawn(watch).map(drop)).map_err(|e| format!("no memory thread: {e}"))
}

fn replay_limit(text: Option<std::ffi::OsString>) -> Result<Option<u64>, String> {
    let Some(text) = text else { return Ok(None) };
    let bytes = text.to_str().and_then(|text| text.parse::<u64>().ok());
    let shown = text.display();
    let error = || format!("{ENV_REPLAY_LIMIT} is {shown}, not a number of bytes");
    bytes.filter(|bytes| *bytes > 0).map(Some).ok_or_else(error)
}

/// Ends the process as an out-of-memory kill: `SIGKILL`, or on Windows the
/// out-of-memory status. The CLI reads either as the recorded crash.
fn end_out_of_memory() -> ! {
    // SAFETY: plain calls that end this process.
    #[cfg(unix)]
    unsafe {
        // `kill` can return before the signal ends the process. The thread
        // waits for it, so `abort` below cannot end the app first as SIGABRT.
        if libc::kill(libc::getpid(), libc::SIGKILL) == 0 {
            loop {
                libc::pause();
            }
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // TerminateProcess is asynchronous too.
        if TerminateProcess(GetCurrentProcess(), 0xC000_0017) != 0 {
            loop {
                std::thread::park();
            }
        }
    }
    std::process::abort()
}

/// Reads memory use every `MEMORY_POLL` until `wait` gives a value, which it
/// returns. `on_pressure` runs once per episode.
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
        if (group.current_bytes()).is_some_and(|bytes| pressure.observe(bytes)) {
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
    fn a_replay_limit_is_a_positive_number_of_bytes() {
        let limit = |text: &str| replay_limit(Some(text.into()));
        assert_eq!(limit("536870912"), Ok(Some(536_870_912)));
        assert_eq!(replay_limit(None), Ok(None));
        for bad in ["0", "-1", "512m", "", "18446744073709551616"] {
            assert!(limit(bad).unwrap_err().contains(ENV_REPLAY_LIMIT), "{bad}");
        }
    }

    #[test]
    fn peak_memory_is_known() {
        let peak = peak_bytes().unwrap();
        assert!(peak > 1024 * 1024, "peak {peak}");
    }

    #[test]
    fn allocated_files_have_their_blocks() {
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
        assert_eq!(file.metadata().unwrap().len(), bytes);
        let allocated = allocated_bytes(&file);
        assert!(allocated >= bytes, "{allocated} bytes allocated");
    }

    #[cfg(unix)]
    fn allocated_bytes(file: &File) -> u64 {
        std::os::unix::fs::MetadataExt::blocks(&file.metadata().unwrap()) * 512
    }

    /// The allocation size that NTFS keeps for the file.
    #[cfg(windows)]
    fn allocated_bytes(file: &File) -> u64 {
        use std::os::windows::io::AsRawHandle as _;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
        };
        // SAFETY: plain data, which the call fills.
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        let size = u32::try_from(std::mem::size_of::<FILE_STANDARD_INFO>()).unwrap();
        let info_ptr = (&raw mut info).cast();
        // SAFETY: the handle stays open in `file`, and the buffer has `size` bytes.
        let done = unsafe {
            GetFileInformationByHandleEx(file.as_raw_handle(), FileStandardInfo, info_ptr, size)
        };
        assert_ne!(done, 0, "{}", std::io::Error::last_os_error());
        u64::try_from(info.AllocationSize).unwrap()
    }

    #[test]
    fn cgroup_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup = Cgroup(dir.path().to_path_buf());
        assert_eq!(cgroup.limit_bytes(), None);
        std::fs::write(dir.path().join("memory.max"), "max\n").unwrap();
        assert_eq!(cgroup.limit_bytes(), None);
        std::fs::write(dir.path().join("memory.max"), "268435456\n").unwrap();
        std::fs::write(dir.path().join("memory.current"), "1000\n").unwrap();
        assert_eq!(cgroup.limit_bytes(), Some(268_435_456));
        assert_eq!(cgroup.current_bytes(), Some(1000));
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

    /// `kill` delivers the signal later, so the watch thread could reach
    /// `abort` first. The app then ended with SIGABRT, and replay of an
    /// out-of-memory crash gave `different_failure` about one time in ten.
    /// `TerminateProcess` on Windows is asynchronous too.
    #[test]
    fn the_replay_limit_ends_the_app_as_an_out_of_memory_kill() {
        // Set in the child run, which ends itself.
        const ENV_END_CHILD: &str = "REPROIT_TEST_END_OUT_OF_MEMORY";
        if std::env::var_os(ENV_END_CHILD).is_some() {
            // As in replay: the memory thread ends the app.
            let watch = std::thread::spawn(|| end_out_of_memory());
            let _ = watch.join();
            unreachable!("the process must end");
        }
        let test = "memory::tests::the_replay_limit_ends_the_app_as_an_out_of_memory_kill";
        let exe = std::env::current_exe().unwrap();
        for run in 0..100 {
            let mut child = std::process::Command::new(&exe);
            child
                .args(["--exact", test, "--test-threads=1"])
                .env(ENV_END_CHILD, "1");
            let status = child.stdout(std::process::Stdio::null()).status().unwrap();
            #[cfg(unix)]
            let killed =
                std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL);
            // The out-of-memory status of `end_out_of_memory`.
            #[cfg(windows)]
            let killed = status.code().map(i32::cast_unsigned) == Some(0xC000_0017);
            assert!(killed, "run {run}: {status}");
        }
    }
}
