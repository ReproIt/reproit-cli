//! Windows: an `AppContainer` without capabilities. An `AppContainer` process
//! without `internetClient` or `privateNetworkClientServer` has no network,
//! loopback included. It can reach only files whose ACL grants its SID, so
//! the helper grants the replay directory (the socket), the project, and the
//! program's directory.
//!
//! The CLI starts itself as a helper (`reproit __sandbox`). The helper starts
//! the app in the `AppContainer` inside a job object that kills the app when
//! the helper ends, waits, and exits with the app's exit code.

// Win32 calls have no safe wrapper in the standard library. Each `unsafe`
// block below states the invariant it relies on.
#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::process::{Command, ExitCode};

use windows_sys::Win32::Foundation::GENERIC_ALL;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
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
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

const CONTAINER_NAME: &str = "reproit.replay";
const ALREADY_EXISTS: i32 = 0x8007_00B7_u32.cast_signed();

/// `args`: the replay directory, the project root, `--`, then the app argv.
pub fn run_helper(args: &[String]) -> ExitCode {
    let Some(split) = args.iter().position(|arg| arg == "--") else {
        eprintln!("error: sandbox helper: missing --");
        return ExitCode::from(2);
    };
    let (Some(replay_dir), Some(project_root)) = (args.first(), args.get(1)) else {
        eprintln!("error: sandbox helper: missing directories");
        return ExitCode::from(2);
    };
    let app_argv = &args[split + 1..];
    if app_argv.is_empty() {
        eprintln!("error: sandbox helper: no program");
        return ExitCode::from(2);
    }
    match run(Path::new(replay_dir), Path::new(project_root), app_argv) {
        Ok(code) => u8::try_from(code).map_or_else(
            |_| {
                // An NTSTATUS such as 0xC0000005 (an access violation). The
                // CLI reads the full code to tell how the app crashed.
                eprintln!("error: sandbox: the app ended with status {code:#010x}");
                std::process::exit(i32::from_ne_bytes(code.to_ne_bytes()))
            },
            ExitCode::from,
        ),
        Err(reason) => {
            eprintln!("error: sandbox: {reason}");
            ExitCode::from(126)
        }
    }
}

fn run(replay_dir: &Path, project_root: &Path, argv: &[String]) -> Result<u32, String> {
    let sid = ContainerSid::open()?;
    let sid_text = sid.to_text()?;
    grant(&sid_text, replay_dir, "(OI)(CI)F")?;
    grant(&sid_text, project_root, "(OI)(CI)RX")?;
    if let Some(dir) = program_dir(&argv[0]) {
        grant(&sid_text, &dir, "(OI)(CI)RX")?;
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
        let name = wide(CONTAINER_NAME);
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: the name strings are NUL-terminated and live for the call.
        // No capabilities are passed, so the count is 0 with a null array.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                std::ptr::null(),
                0,
                &raw mut sid,
            )
        };
        if created == ALREADY_EXISTS {
            // SAFETY: as above; `sid` receives a SID that FreeSid releases.
            let derived =
                unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &raw mut sid) };
            if derived != 0 {
                return Err(format!(
                    "cannot open the AppContainer profile: {derived:#x}"
                ));
            }
        } else if created != 0 {
            return Err(format!(
                "cannot create the AppContainer profile: {created:#x}"
            ));
        }
        Ok(ContainerSid(sid))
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
        unsafe {
            FreeSid(self.0);
        }
    }
}

/// User32 initialization in the app opens the window station and the
/// desktop. In a session without a console user (SSH, CI services) the
/// `AppContainer` has no access to them, and every process fails with
/// `STATUS_DLL_INIT_FAILED`. Granting the SID access to both fixes that.
fn grant_session(sid: &ContainerSid) -> Result<(), String> {
    // SAFETY: both functions return handles owned by the process and the
    // thread, which must not be closed.
    let (station, desktop) = unsafe {
        (
            GetProcessWindowStation(),
            GetThreadDesktop(GetCurrentThreadId()),
        )
    };
    for (handle, name) in [
        (station.cast::<std::ffi::c_void>(), "window station"),
        (desktop.cast::<std::ffi::c_void>(), "desktop"),
    ] {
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
    let status = Command::new("icacls")
        .arg(path)
        .arg("/grant")
        .arg(format!("*{sid}:{rights}"))
        .arg("/Q")
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run icacls: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("icacls cannot grant access to {}", path.display()))
    }
}

/// Node.js resolves the real path of the entry script with `lstat` on every
/// parent directory, and an `AppContainer` may not read `C:\`. With the
/// symlink flags Node.js keeps the given paths and needs no parent access.
fn node_without_realpath(argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    let is_node = Path::new(&argv[0])
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("node"));
    if is_node {
        argv.splice(
            1..1,
            [
                "--preserve-symlinks".to_owned(),
                "--preserve-symlinks-main".to_owned(),
            ],
        );
    }
    argv
}

/// The directory of the program. A bare name (`node`) is looked up on `PATH`,
/// because a user-wide install (`WinGet` puts Node.js under `AppData`) is not
/// readable by an `AppContainer` until it is granted.
fn program_dir(program: &str) -> Option<std::path::PathBuf> {
    let bases: Vec<std::path::PathBuf> = if program.contains(['/', '\\']) {
        vec![Path::new(program).to_path_buf()]
    } else {
        std::env::var_os("PATH")
            .map(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(program))
                    .collect()
            })
            .unwrap_or_default()
    };
    let candidates: Vec<std::path::PathBuf> = bases
        .iter()
        .flat_map(|base| [base.clone(), base.with_extension("exe")])
        .filter(|candidate| candidate.is_file())
        .collect();
    candidates
        .iter()
        .find_map(|candidate| candidate.canonicalize().ok())
        .and_then(|found| found.parent().map(Path::to_path_buf))
}

pub(crate) struct Job(pub(crate) HANDLE);

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW. Closing the last
        // handle kills the app, which is the intent when the helper ends.
        unsafe {
            CloseHandle(self.0);
        }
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
    unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(std::mem::size_of_val(&limits)).unwrap_or(0);
        let set = SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size,
        );
        if set == 0 {
            return Err("cannot configure the job object".into());
        }
    }
    Ok(job)
}

fn start_in_container(sid: &ContainerSid, argv: &[String]) -> Result<PROCESS_INFORMATION, String> {
    let mut command_line = wide(
        &argv
            .iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: std::ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let mut size = 0_usize;
    // SAFETY: the first call only reports the size of a one-attribute list.
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &raw mut size);
    }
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
            return Err(format!(
                "cannot start {}: {}",
                argv[0],
                std::io::Error::last_os_error()
            ));
        }
        Ok(process)
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Quotes one argument by the rules of `CommandLineToArgvW`.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}
