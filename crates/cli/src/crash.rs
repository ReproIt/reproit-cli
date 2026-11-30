//! How a process ended, as a portable crash kind. `reproit run` uses it for
//! the supervised app, and replay uses it for the replayed app, so a crash
//! recorded on Linux compares with a replay on macOS or Windows.

use std::process::ExitStatus;

use reproit_record::CrashKind;

/// The crash kind of an exit status. None for a successful exit.
pub fn kind_of(status: ExitStatus) -> Option<CrashKind> {
    if status.success() {
        return None;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(CrashKind::Signal {
            name: signal_name(signal),
        });
    }
    let code = status.code()?;
    Some(windows_crash(code).unwrap_or(CrashKind::ExitCode { code }))
}

/// The portable name of a Unix signal number on this host.
#[cfg(unix)]
pub fn signal_name(signal: i32) -> String {
    let known = [
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGUSR2, "SIGUSR2"),
    ];
    known
        .iter()
        .find(|(number, _)| *number == signal)
        .map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).to_owned())
}

/// Windows ends a crashed process with an NTSTATUS exit code. The codes
/// that mean the same as a Unix crash signal get that signal's name.
fn windows_crash(code: i32) -> Option<CrashKind> {
    if !cfg!(windows) {
        return None;
    }
    let name = match u32::from_ne_bytes(code.to_ne_bytes()) {
        // An access violation, and a stack overflow.
        0xC000_0005 | 0xC000_00FD => "SIGSEGV",
        0xC000_001D => "SIGILL",
        0xC000_0094 | 0xC000_008E => "SIGFPE",
        // A fast fail (Rust aborts this way) and a C runtime abort.
        0xC000_0409 | 0xC000_0602 | 3 => "SIGABRT",
        _ => return None,
    };
    Some(CrashKind::Signal { name: name.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn signals_get_portable_names() {
        assert_eq!(signal_name(libc::SIGSEGV), "SIGSEGV");
        assert_eq!(signal_name(libc::SIGBUS), "SIGBUS");
        assert_eq!(signal_name(libc::SIGKILL), "SIGKILL");
        assert_eq!(signal_name(77), "SIG77");
        let status = std::process::Command::new("sh")
            .args(["-c", "kill -SEGV $$"])
            .status()
            .unwrap();
        let segv = CrashKind::Signal {
            name: "SIGSEGV".into(),
        };
        assert_eq!(kind_of(status), Some(segv));
        let exit = std::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .status()
            .unwrap();
        assert_eq!(kind_of(exit), Some(CrashKind::ExitCode { code: 3 }));
    }

    #[test]
    fn windows_codes_map_only_on_windows() {
        let access_violation = i32::from_ne_bytes(0xC000_0005_u32.to_ne_bytes());
        assert_eq!(windows_crash(access_violation).is_some(), cfg!(windows));
        assert_eq!(windows_crash(42), None);
    }
}
