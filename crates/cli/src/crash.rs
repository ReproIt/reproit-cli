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
    Some(if cfg!(windows) {
        windows_kind(code.cast_unsigned())
    } else {
        CrashKind::ExitCode { code }
    })
}

#[cfg(unix)]
pub fn signal_name(signal: i32) -> String {
    const NAMES: [(libc::c_int, &str); 18] = [
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
        (libc::SIGSYS, "SIGSYS"),
    ];
    NAMES
        .iter()
        .find(|(number, _)| *number == signal)
        .map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).to_owned())
}

/// Windows crash codes get the name of the Unix signal with the same
/// meaning, so a capture compares the same on every host.
pub fn windows_kind(code: u32) -> CrashKind {
    let name = match code {
        0xC000_0005 | 0xC000_00FD => "SIGSEGV",
        0xC000_0006 => "SIGBUS",
        0xC000_001D | 0xC000_0096 => "SIGILL",
        0xC000_008C..=0xC000_0095 => "SIGFPE",
        0xC000_0409 | 0xC000_0602 | 3 => "SIGABRT",
        0xC000_013A => "SIGINT",
        0xC000_0017 => return CrashKind::OutOfMemory,
        _ => {
            return CrashKind::ExitCode {
                code: code.cast_signed(),
            };
        }
    };
    CrashKind::Signal { name: name.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(name: &str) -> CrashKind {
        CrashKind::Signal { name: name.into() }
    }

    #[cfg(unix)]
    #[test]
    fn exit_statuses_get_portable_kinds() {
        let status = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .status()
                .unwrap()
        };
        assert_eq!(kind_of(status("kill -SEGV $$")), Some(signal("SIGSEGV")));
        assert_eq!(
            kind_of(status("exit 3")),
            Some(CrashKind::ExitCode { code: 3 })
        );
        assert_eq!(kind_of(status("exit 0")), None);
        assert_eq!(signal_name(libc::SIGABRT), "SIGABRT");
        assert_eq!(signal_name(libc::SIGBUS), "SIGBUS");
        assert_eq!(signal_name(64), "SIG64");
    }

    #[test]
    fn windows_crash_codes_map_to_signal_names() {
        assert_eq!(windows_kind(0xC000_0005), signal("SIGSEGV"));
        assert_eq!(windows_kind(0xC000_00FD), signal("SIGSEGV"));
        assert_eq!(windows_kind(0xC000_0409), signal("SIGABRT"));
        assert_eq!(windows_kind(0xC000_0602), signal("SIGABRT"));
        assert_eq!(windows_kind(3), signal("SIGABRT"));
        assert_eq!(windows_kind(0xC000_0094), signal("SIGFPE"));
        assert_eq!(windows_kind(0xC000_013A), signal("SIGINT"));
        assert_eq!(windows_kind(0xC000_0017), CrashKind::OutOfMemory);
        assert_eq!(windows_kind(1), CrashKind::ExitCode { code: 1 });
    }
}
