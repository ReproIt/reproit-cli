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
use std::process::{Command, ExitCode};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_WINDOW_OBJECT,
    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, FreeSid, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_CAPABILITIES,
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
    CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentThreadId, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use crate::app;

const CONTAINER_NAME: &str = "reproit.replay";
const ALREADY_EXISTS: i32 = 0x8007_00B7_u32.cast_signed();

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
    let sid = ContainerSid::open()?;
    let sid_text = sid.to_text()?;
    grant(&sid_text, replay_dir, "(OI)(CI)F")?;
    grant_tree(&sid_text, project_root)?;
    let roots = super::packages::package_roots(project_root);
    let roots = roots.map_err(|e| format!("cannot list the package folders: {e}"))?;
    let inside = project_root.canonicalize();
    let inside = inside.map_err(|e| format!("cannot read the project root: {e}"))?;
    let outside = roots.into_iter().filter(|dir| !dir.starts_with(&inside));
    for dir in outside.chain(program_dir(&argv[0])) {
        grant_tree(&sid_text, &dir)?;
    }
    grant_session(&sid)?;
    let job = kill_on_close_job()?;
    let argv = node_without_realpath(argv);
    let process = start_in_container(&sid, &argv)?;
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
        grant_object(handle, sid.0)
            .map_err(|code| format!("cannot grant the {name}: error {code}"))?;
    }
    Ok(())
}

fn grant_object(handle: HANDLE, sid: PSID) -> Result<(), u32> {
    let mut old: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle` is a valid window object. GetSecurityInfo allocates
    // `descriptor` (freed with LocalFree), and `old` points into it.
    // SetEntriesInAclW allocates `new` (freed with LocalFree). The trustee
    // name is the SID pointer, as TRUSTEE_IS_SID requires.
    unsafe {
        let got = GetSecurityInfo(
            handle,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut old,
            std::ptr::null_mut(),
            &raw mut descriptor,
        );
        if got != 0 {
            return Err(got);
        }
        let mut entry: EXPLICIT_ACCESS_W = std::mem::zeroed();
        entry.grfAccessPermissions = GENERIC_ALL;
        entry.grfAccessMode = GRANT_ACCESS;
        entry.grfInheritance = NO_INHERITANCE;
        entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
        entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
        entry.Trustee.ptstrName = sid.cast();
        let mut new: *mut ACL = std::ptr::null_mut();
        let mut result = SetEntriesInAclW(1, &raw const entry, old, &raw mut new);
        if result == 0 {
            result = SetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new,
                std::ptr::null(),
            );
            LocalFree(new.cast());
        }
        LocalFree(descriptor.cast());
        if result == 0 { Ok(()) } else { Err(result) }
    }
}

/// Grants the `AppContainer` SID access to `path` with `icacls`, which also
/// applies the rights to files that exist already (the replay socket).
fn grant(sid: &str, path: &Path, rights: &str) -> Result<(), String> {
    let (mut icacls, grant) = (Command::new("icacls"), format!("*{sid}:{rights}"));
    icacls.arg(path).args(["/grant", &grant, "/Q"]);
    let status = icacls.stdout(std::process::Stdio::null()).status();
    let status = status.map_err(|e| format!("cannot run icacls: {e}"))?;
    let failed = || format!("icacls cannot grant access to {}", path.display());
    status.success().then_some(()).ok_or_else(failed)
}

/// Read access to `dir` and below. `icacls /grant` writes each file (1.5 s for
/// `node_modules`), so a granted folder stays: new files inherit the entry.
fn grant_tree(sid: &str, dir: &Path) -> Result<(), String> {
    let listed = Command::new("icacls").arg(dir).output();
    let listed = listed.map_err(|e| format!("cannot run icacls: {e}"))?;
    let entry = format!("{sid}:(OI)(CI)(RX)");
    let text = String::from_utf8_lossy(&listed.stdout);
    if text.lines().any(|line| line.trim_end().ends_with(&entry)) {
        return Ok(());
    }
    grant(sid, dir, "(OI)(CI)RX")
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

/// The directory of the program. A bare name (`node`) is looked up on `PATH`,
/// because a user-wide install (`WinGet` puts Node.js under `AppData`) is not
/// readable by an `AppContainer` until it is granted.
fn program_dir(program: &str) -> Option<PathBuf> {
    let bases: Vec<PathBuf> = if program.contains(['/', '\\']) {
        vec![PathBuf::from(program)]
    } else {
        let path = std::env::var_os("PATH")?;
        let dirs = std::env::split_paths(&path);
        dirs.map(|dir| dir.join(program)).collect()
    };
    let exe = |base: &PathBuf| [base.clone(), base.with_extension("exe")];
    let mut found = bases.iter().flat_map(exe).filter(|c| c.is_file());
    let found = found.find_map(|candidate| candidate.canonicalize().ok())?;
    found.parent().map(Path::to_path_buf)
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

fn start_in_container(sid: &ContainerSid, argv: &[String]) -> Result<PROCESS_INFORMATION, String> {
    let quoted: Vec<String> = argv.iter().map(|arg| quote(arg)).collect();
    let mut command_line = wide(&quoted.join(" "));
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
                std::ptr::null(),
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
            return Err(format!("cannot start {}: {error}", argv[0]));
        }
        Ok(process)
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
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

    fn acl(path: &Path) -> String {
        let listed = Command::new("icacls").arg(path).output().unwrap();
        String::from_utf8_lossy(&listed.stdout).into_owned()
    }

    /// The second grant leaves the folder as it is, and a file made after
    /// the first grant inherits the entry, so the app can read it.
    #[test]
    fn a_granted_folder_is_not_granted_again_and_new_files_inherit() {
        let sid = ContainerSid::open().unwrap().to_text().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        std::fs::write(&old, "").unwrap();
        grant_tree(&sid, dir.path()).unwrap();
        assert!(
            acl(&old).contains(&format!("{sid}:(I)(RX)")),
            "{}",
            acl(&old)
        );
        // A file whose own ACL no longer has the entry stays so after the
        // second call: icacls did not run on the tree again.
        // Two calls: in one call icacls removes the entry before it copies
        // the inherited entries, so the copy brings the entry back.
        let icacls = |args: &[&str]| Command::new("icacls").arg(&old).args(args).status();
        assert!(icacls(&["/inheritance:d", "/Q"]).unwrap().success());
        let entry = format!("*{sid}");
        assert!(icacls(&["/remove:g", &entry, "/Q"]).unwrap().success());
        grant_tree(&sid, dir.path()).unwrap();
        assert!(!acl(&old).contains(&sid), "{}", acl(&old));
        let new = dir.path().join("new");
        std::fs::write(&new, "").unwrap();
        assert!(
            acl(&new).contains(&format!("{sid}:(I)(RX)")),
            "{}",
            acl(&new)
        );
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
}
