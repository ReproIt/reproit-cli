//! Windows: an `AppContainer` without `internetClient` or
//! `privateNetworkClientServer` has no network. Loopback reaches only a
//! listener in the same container, such as a seeded bridge of the app. The
//! app reaches only files whose ACL grants its SID: the replay directory (the socket), the
//! project, its package folders, and the program's directory. A job object kills the app when
//! the helper ends, and the helper exits with the app's exit code.

// Win32 calls have no safe wrapper in the standard library. Each `unsafe`
// block below states the invariant it relies on.
#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_ALL, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{FreeSid, NO_INHERITANCE, PSID, SECURITY_CAPABILITIES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::StationsAndDesktops::{GetProcessWindowStation, GetThreadDesktop};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateMutexW, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentThreadId, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ReleaseMutex, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::app;

mod acl;

const CONTAINER_NAME: &str = "reproit.replay";
const ALREADY_EXISTS: i32 = 0x8007_00B7_u32.cast_signed();
/// The longest wait for the profile lock, in ms. A holder keeps it for one Win32 call.
const LOCK_WAIT_MS: u32 = 30_000;
/// The rights of `icacls` `(RX)`: read and run.
const READ_EXECUTE: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;

pub fn run_helper(replay_dir: &Path, project_root: &Path, argv: &[String]) -> ExitCode {
    let result = run(replay_dir, project_root, argv);
    let Ok(code) = result.inspect_err(|reason| eprintln!("error: sandbox: {reason}")) else {
        return ExitCode::from(126);
    };
    if let Ok(small) = u8::try_from(code) {
        return ExitCode::from(small);
    }
    // An NTSTATUS such as 0xC0000005 (an access violation). The CLI reads the
    // full code to tell how the app crashed.
    eprintln!("error: sandbox: the app ended with status {code:#010x}");
    std::process::exit(i32::from_ne_bytes(code.to_ne_bytes()))
}

fn run(replay_dir: &Path, project_root: &Path, argv: &[String]) -> Result<u32, String> {
    let sid = ProfileLock::take().and_then(|_lock| ContainerSid::open())?;
    grant(sid.0, replay_dir, FILE_ALL_ACCESS)?;
    grant_tree(sid.0, project_root)?;
    let roots = super::packages::package_roots(project_root);
    let roots = roots.map_err(|e| format!("cannot list the package folders: {e}"))?;
    let inside = project_root.canonicalize();
    let inside = inside.map_err(|e| format!("cannot read the project root: {e}"))?;
    let outside = roots.into_iter().filter(|dir| !dir.starts_with(&inside));
    let program = program_path(&argv[0])?;
    let real = program
        .canonicalize()
        .map_err(|e| format!("cannot read {}: {e}", program.display()))?;
    let dirs = outside.chain(real.parent().map(Path::to_path_buf));
    let python = super::packages::python_roots(&real).unwrap_or_default();
    for dir in dirs.chain(python.iter().cloned()) {
        grant_tree(sid.0, &dir)?;
    }
    // uv links each package file to its cache, and the file keeps the
    // protected DACL it has there, so it inherits no grant of its folder.
    python
        .first()
        .map_or(Ok(()), |venv| grant_files(sid.0, venv))?;
    grant_session(&sid)?;
    let job = kill_on_close_job()?;
    let argv = node_without_realpath(argv);
    let process =
        ProfileLock::take().and_then(|_lock| start_in_container(&sid, &program, &argv))?;
    // SAFETY: both handles are valid: `job` from CreateJobObjectW and the
    // process and thread handles from CreateProcessW, which succeeded.
    unsafe {
        let assigned = AssignProcessToJobObject(job.0, process.hProcess);
        ResumeThread(process.hThread);
        CloseHandle(process.hThread);
        if assigned == 0 {
            CloseHandle(process.hProcess);
            return Err("cannot put the app in a job object".into());
        }
        WaitForSingleObject(process.hProcess, INFINITE);
        let mut code = 1_u32;
        GetExitCodeProcess(process.hProcess, &raw mut code);
        CloseHandle(process.hProcess);
        Ok(code)
    }
}

/// Lets one helper of this session at a time use the `AppContainer` profile. With 48 helpers
/// at once, 6% failed: `CreateAppContainerProfile` with sharing violations and missing paths,
/// and `CreateProcessW` next to it with "file not found" for a program that is there
/// (decision 350). Under the lock, 0 failed.
struct ProfileLock(HANDLE);

impl ProfileLock {
    fn take() -> Result<ProfileLock, String> {
        let name = wide("Local\\reproit.replay.profile");
        // SAFETY: the name is NUL-terminated and lives for the call. Null
        // security attributes give the default ACL, and 0: not owned yet.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if mutex.is_null() {
            let error = std::io::Error::last_os_error();
            return Err(format!(
                "cannot make the AppContainer profile lock: {error}"
            ));
        }
        // SAFETY: `mutex` is a valid handle. An abandoned mutex (its holder
        // ended) is owned by this thread all the same.
        let waited = unsafe { WaitForSingleObject(mutex, LOCK_WAIT_MS) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            return Ok(ProfileLock(mutex));
        }
        // SAFETY: `mutex` is valid and not owned, so it is only closed.
        unsafe { CloseHandle(mutex) };
        Err(format!(
            "the AppContainer profile lock was not free within {LOCK_WAIT_MS} ms"
        ))
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // SAFETY: this thread owns the mutex, which `take` waited for.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// The `AppContainer` SID, made once per machine.
struct ContainerSid(PSID);

impl ContainerSid {
    fn open() -> Result<ContainerSid, String> {
        let wide_name = wide(CONTAINER_NAME);
        let (name, mut sid): (_, PSID) = (wide_name.as_ptr(), std::ptr::null_mut());
        // SAFETY: the name string is NUL-terminated and lives for the call.
        // No capabilities are passed, so the count is 0 with a null array.
        let created = unsafe {
            CreateAppContainerProfile(name, name, name, std::ptr::null(), 0, &raw mut sid)
        };
        let (status, verb) = if created == ALREADY_EXISTS {
            // SAFETY: as above. `sid` receives a SID that FreeSid releases.
            let derived = unsafe { DeriveAppContainerSidFromAppContainerName(name, &raw mut sid) };
            (derived, "open")
        } else {
            (created, "create")
        };
        let failed = || format!("cannot {verb} the AppContainer profile: {status:#x}");
        (status == 0).then(|| ContainerSid(sid)).ok_or_else(failed)
    }
}

impl Drop for ContainerSid {
    fn drop(&mut self) {
        // SAFETY: the SID came from one of the AppContainer functions above,
        // which document FreeSid as its release function.
        unsafe { FreeSid(self.0) };
    }
}

/// User32 initialization in the app opens the window station and the
/// desktop. In a session without a console user (SSH, CI services) the
/// `AppContainer` has no access to them, and every process fails with
/// `STATUS_DLL_INIT_FAILED`. Granting the SID access to both fixes that.
fn grant_session(sid: &ContainerSid) -> Result<(), String> {
    // SAFETY: both functions return handles owned by the process and the
    // thread, which must not be closed.
    let station = unsafe { GetProcessWindowStation() }.cast::<std::ffi::c_void>();
    // SAFETY: as above.
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.cast::<std::ffi::c_void>();
    for (handle, name) in [(station, "window station"), (desktop, "desktop")] {
        if handle.is_null() {
            return Err(format!("no {name}"));
        }
        let window = acl::Object::Window(handle);
        acl::grant(&window, sid.0, GENERIC_ALL, NO_INHERITANCE)
            .map_err(|code| format!("cannot grant the {name}: error {code}"))?;
    }
    Ok(())
}

/// Grants the `AppContainer` SID `mask` on `path` and below. The system also
/// applies the entry to files that exist already (the replay socket).
fn grant(sid: PSID, path: &Path, mask: u32) -> Result<(), String> {
    let failed = |code| format!("cannot grant access to {}: error {code}", path.display());
    acl::grant(&acl::Object::file(path), sid, mask, acl::TREE).map_err(failed)
}

/// Read access to `dir` and below. A grant writes each file below (1.5 s for
/// `node_modules`), so a granted folder stays: new files inherit the entry.
fn grant_tree(sid: PSID, dir: &Path) -> Result<(), String> {
    let failed = |code| format!("cannot read the access of {}: error {code}", dir.display());
    if acl::granted(dir, sid, READ_EXECUTE).map_err(failed)? {
        return Ok(());
    }
    grant(sid, dir, READ_EXECUTE)
}

/// Read access, as an own entry, to each file below `dir` that the container
/// cannot read yet. Links are not followed.
fn grant_files(sid: PSID, dir: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot list {}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let (path, kind) = (entry.path(), entry.file_type().map_err(failed)?);
        let unread = |code| format!("cannot read the access of {}: error {code}", path.display());
        if kind.is_dir() {
            grant_files(sid, &path)?;
        } else if kind.is_file() && !acl::allows(&path, sid, READ_EXECUTE).map_err(unread)? {
            let refused = |code| format!("cannot grant access to {}: error {code}", path.display());
            acl::grant(&acl::Object::file(&path), sid, READ_EXECUTE, 0).map_err(refused)?;
        }
    }
    Ok(())
}

/// Node.js resolves the real path of the entry script with `lstat` on every
/// parent directory, and an `AppContainer` may not read `C:\`. With the
/// symlink flags Node.js keeps the given paths and needs no parent access.
fn node_without_realpath(argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    if app::is_node(&argv[0]) {
        let flags = ["--preserve-symlinks", "--preserve-symlinks-main"].map(String::from);
        argv.splice(1..1, flags);
    }
    argv
}

/// The program's path, found once here and passed to `CreateProcessW`, so
/// the start does not search again. A bare name (`node`) is looked up on
/// `PATH`, because a user-wide install (`WinGet` puts Node.js under
/// `AppData`) is not readable by an `AppContainer` until it is granted.
fn program_path(program: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let bases: Vec<PathBuf> = if program.contains(['/', '\\']) {
        vec![PathBuf::from(program)]
    } else {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .collect()
    };
    let exe = |base: &PathBuf| [base.clone(), base.with_extension("exe")];
    let found = bases
        .iter()
        .flat_map(exe)
        .find(|candidate| candidate.is_file());
    let path = path.to_string_lossy();
    found.ok_or_else(|| format!("cannot find {program} in the folders of PATH ({path})"))
}

pub(crate) struct Job(pub(crate) HANDLE);

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW. Closing the last
        // handle kills the app, which is the intent when the helper ends.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) fn kill_on_close_job() -> Result<Job, String> {
    // SAFETY: null arguments ask for an unnamed job with default security.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err("cannot create a job object".into());
    }
    let job = Job(handle);
    // SAFETY: the structure is plain data, zero is a valid start value, and
    // the size passed matches the structure.
    let set = unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            u32::try_from(std::mem::size_of_val(&limits)).unwrap_or(0),
        )
    };
    if set == 0 {
        return Err("cannot configure the job object".into());
    }
    Ok(job)
}

fn start_in_container(
    sid: &ContainerSid,
    program: &Path,
    argv: &[String],
) -> Result<PROCESS_INFORMATION, String> {
    let quoted: Vec<String> = argv.iter().map(|arg| quote(arg)).collect();
    let mut command_line = wide(quoted.join(" "));
    let program_wide = wide(program);
    // No capabilities: the zero count with a null array is the default.
    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        ..Default::default()
    };
    let mut size = 0_usize;
    // SAFETY: the first call only reports the size of a one-attribute list.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &raw mut size) };
    let mut buffer = vec![0_u8; size];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    // SAFETY: `buffer` has the size the first call reported and outlives the
    // list; `capabilities` outlives CreateProcessW; the standard handles are
    // the helper's own, which it inherited and may pass on.
    unsafe {
        if InitializeProcThreadAttributeList(list, 1, 0, &raw mut size) == 0 {
            return Err("cannot initialize the process attributes".into());
        }
        let updated = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            (&raw mut capabilities).cast(),
            std::mem::size_of::<SECURITY_CAPABILITIES>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        let mut startup: STARTUPINFOEXW = std::mem::zeroed();
        startup.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).unwrap_or(0);
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
        startup.StartupInfo.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
        startup.StartupInfo.hStdError = GetStdHandle(STD_ERROR_HANDLE);
        startup.lpAttributeList = list;
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let created = updated != 0
            && CreateProcessW(
                program_wide.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                std::ptr::null(),
                std::ptr::null(),
                &raw const startup.StartupInfo,
                &raw mut process,
            ) != 0;
        DeleteProcThreadAttributeList(list);
        if !created {
            let error = std::io::Error::last_os_error();
            return Err(format!("cannot start {}: {error}", program.display()));
        }
        Ok(process)
    }
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// Quotes one argument by the rules of `CommandLineToArgvW`.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        // A quote doubles the backslashes before it and takes one more.
        let quote = usize::from(c == '"');
        quoted.push_str(&"\\".repeat(backslashes * (1 + quote) + quote));
        quoted.push(c);
        backslashes = 0;
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    impl ContainerSid {
        fn to_text(&self) -> Result<String, String> {
            let mut text: *mut u16 = std::ptr::null_mut();
            // SAFETY: `self.0` is a valid SID; the function allocates `text`,
            // which is read up to its NUL and then freed with LocalFree.
            unsafe {
                if ConvertSidToStringSidW(self.0, &raw mut text) == 0 {
                    return Err("cannot convert the AppContainer SID".into());
                }
                // A SID string is far shorter than 1,024 characters.
                let length = (0..1_024).take_while(|&i| *text.add(i) != 0).count();
                let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
                LocalFree(text.cast());
                Ok(value)
            }
        }
    }

    fn acl(path: &Path) -> String {
        let listed = Command::new("icacls").arg(path).output().unwrap();
        String::from_utf8_lossy(&listed.stdout).into_owned()
    }

    /// The grants give the rights that `icacls` gave, read back with
    /// `icacls`: full access to the replay folder and what is in it, and
    /// read access to a tree.
    #[test]
    fn a_grant_gives_the_rights_of_icacls() {
        let container = ContainerSid::open().unwrap();
        let sid = container.to_text().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (replay, tree) = (dir.path().join("replay"), dir.path().join("tree"));
        for folder in [&replay, &tree] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("file"), "").unwrap();
        }
        grant(container.0, &replay, FILE_ALL_ACCESS).unwrap();
        grant_tree(container.0, &tree).unwrap();
        for (path, entry) in [
            (replay.clone(), "(OI)(CI)(F)"),
            (replay.join("file"), "(I)(F)"),
            (tree.clone(), "(OI)(CI)(RX)"),
            (tree.join("file"), "(I)(RX)"),
        ] {
            let listed = acl(&path);
            assert!(listed.contains(&format!("{sid}:{entry}")), "{listed}");
        }
        assert!(acl::granted(&tree, container.0, READ_EXECUTE).unwrap());
        assert!(!acl::granted(&replay.join("file"), container.0, READ_EXECUTE).unwrap());
        let missing = acl::granted(&dir.path().join("missing"), container.0, READ_EXECUTE);
        assert!(
            missing.is_err(),
            "a missing folder is an error, not a grant"
        );
    }

    /// The second grant leaves the folder as it is, and a file made after
    /// the first grant inherits the entry, so the app can read it.
    #[test]
    fn a_granted_folder_is_not_granted_again_and_new_files_inherit() {
        let container = ContainerSid::open().unwrap();
        let sid = container.to_text().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        std::fs::write(&old, "").unwrap();
        grant_tree(container.0, dir.path()).unwrap();
        assert!(
            acl(&old).contains(&format!("{sid}:(I)(RX)")),
            "{}",
            acl(&old)
        );
        // A file whose own ACL no longer has the entry stays so after the
        // second call: the tree was not granted again.
        // Two calls: in one call icacls removes the entry before it copies
        // the inherited entries, so the copy brings the entry back.
        let icacls = |args: &[&str]| Command::new("icacls").arg(&old).args(args).status();
        assert!(icacls(&["/inheritance:d", "/Q"]).unwrap().success());
        let entry = format!("*{sid}");
        assert!(icacls(&["/remove:g", &entry, "/Q"]).unwrap().success());
        grant_tree(container.0, dir.path()).unwrap();
        assert!(!acl(&old).contains(&sid), "{}", acl(&old));
        let new = dir.path().join("new");
        std::fs::write(&new, "").unwrap();
        assert!(
            acl(&new).contains(&format!("{sid}:(I)(RX)")),
            "{}",
            acl(&new)
        );
    }

    /// uv links a package file to its cache, where it has a protected DACL
    /// without the entry of the venv. Such a file gets an own entry and stays
    /// protected, and a second pass leaves its DACL as it is.
    #[test]
    fn a_linked_file_that_inherits_nothing_gets_its_own_entry() {
        let container = ContainerSid::open().unwrap();
        let sid = container.to_text().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pkg").join("__init__.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        grant_tree(container.0, dir.path()).unwrap();
        let icacls = |args: &[&str]| Command::new("icacls").arg(&file).args(args).status();
        assert!(icacls(&["/inheritance:r", "/Q"]).unwrap().success());
        assert!(
            icacls(&["/grant:r", "*S-1-5-18:F", "/Q"])
                .unwrap()
                .success()
        );
        assert!(!acl(&file).contains(&sid), "{}", acl(&file));
        grant_files(container.0, dir.path()).unwrap();
        let after = acl(&file);
        assert!(after.contains(&format!("{sid}:(RX)")), "{after}");
        assert!(!after.contains("(I)"), "the file inherits again: {after}");
        grant_files(container.0, dir.path()).unwrap();
        assert_eq!(acl(&file), after);
    }

    /// The app reads its packages through a linked `node_modules` (pnpm, a
    /// linked folder) and from a hoisted `node_modules` in a parent folder (a
    /// workspace), both outside the project root.
    #[test]
    fn the_app_reads_linked_and_hoisted_packages() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let package = repo.join("node_modules").join("pkg");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("index.js"), "module.exports = 7;").unwrap();
        let (linked, hoisted) = (dir.path().join("linked"), repo.join("app"));
        for project in [&linked, &hoisted] {
            std::fs::create_dir_all(project).unwrap();
        }
        let mut junction = Command::new("cmd");
        junction
            .args(["/C", "mklink", "/J"])
            .arg(linked.join("node_modules"));
        assert!(
            junction
                .arg(repo.join("node_modules"))
                .output()
                .unwrap()
                .status
                .success()
        );
        for project in [&linked, &hoisted] {
            let app = project.join("app.js");
            std::fs::write(&app, "process.exit(require('pkg') === 7 ? 0 : 3);").unwrap();
            let replay = tempfile::tempdir().unwrap();
            let argv = ["node".to_owned(), app.display().to_string()];
            assert_eq!(
                run(replay.path(), project, &argv),
                Ok(0),
                "{}",
                project.display()
            );
        }
    }

    /// Many helpers at once all start their app. Without the profile lock,
    /// about 6% of 48 helpers at once failed in the profile or the process start. The failures
    /// need separate processes, so each helper is a copy of this test binary that runs
    /// `one_helper`.
    #[test]
    fn helpers_at_once_all_start_their_app() {
        let test = std::env::current_exe().unwrap();
        let name = "sandbox::windows::tests::one_helper";
        let mut helper = Command::new(test);
        helper
            .args([name, "--exact", "--nocapture"])
            .env(ONE_HELPER, "1");
        helper
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // All 48 start before the first is awaited.
        let started: Vec<_> = (0..48).map(|_| helper.spawn().unwrap()).collect();
        let failed: Vec<_> = started
            .into_iter()
            .map(|child| child.wait_with_output().unwrap())
            .filter(|output| !output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stderr).into_owned())
            .collect();
        assert!(
            failed.is_empty(),
            "{} of 48 failed: {failed:?}",
            failed.len()
        );
    }

    const ONE_HELPER: &str = "REPROIT_TEST_ONE_HELPER";

    /// One helper with `node -e 0`, only in a copy that the test above starts.
    #[test]
    fn one_helper() {
        if std::env::var_os(ONE_HELPER).is_none() {
            return;
        }
        let (project, replay) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let argv = ["node", "-e", "0"].map(str::to_owned);
        assert_eq!(run(replay.path(), project.path(), &argv), Ok(0));
    }
}
