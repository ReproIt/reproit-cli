//! How a process ended, as a portable crash kind. `reproit run` uses it for
//! the supervised app, and replay uses it for the replayed app, so a crash
//! recorded on Linux compares with a replay on macOS or Windows.

use std::process::ExitStatus;

use reproit_record::CrashKind;

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The exit code. On Windows it is the full 32-bit value.
    Code(i32),
    /// The Unix signal number that killed the process.
    #[cfg(unix)]
    Signal(i32),
}

impl From<ExitStatus> for Ending {
    fn from(status: ExitStatus) -> Ending {
        #[cfg(unix)]
        if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
            return Ending::Signal(signal);
        }
        Ending::Code(status.code().unwrap_or(1))
    }
}

/// `None` for exit code 0. A cgroup out-of-memory kill replaces the code or
/// the signal, but never exit code 0.
pub fn kind_of(ending: Ending, out_of_memory: bool) -> Option<CrashKind> {
    Some(match ending {
        Ending::Code(0) => return None,
        _ if out_of_memory => CrashKind::OutOfMemory,
        #[cfg(unix)]
        Ending::Signal(signal) => CrashKind::Signal {
            name: signal_name(signal),
        },
        Ending::Code(code) if cfg!(windows) => windows_kind(code.cast_unsigned()),
        Ending::Code(code) => CrashKind::ExitCode { code },
    })
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    macro_rules! named {
        ($($name:ident),*) => { [$((libc::$name, stringify!($name))),*] };
    }
    let names = named![
        SIGHUP, SIGINT, SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGFPE, SIGKILL, SIGUSR1,
        SIGSEGV, SIGUSR2, SIGPIPE, SIGALRM, SIGTERM, SIGXCPU, SIGXFSZ, SIGSYS
    ];
    let found = names.iter().find(|(number, _)| *number == signal);
    found.map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).to_owned())
}

/// Windows crash codes get the name of the Unix signal with the same
/// meaning, so a capture compares the same on every host.
fn windows_kind(raw: u32) -> CrashKind {
    let code = raw.cast_signed();
    let name = match raw {
        0xC000_0005 | 0xC000_00FD => "SIGSEGV",
        0xC000_0006 => "SIGBUS",
        0xC000_001D | 0xC000_0096 => "SIGILL",
        0xC000_008C..=0xC000_0095 => "SIGFPE",
        0xC000_0409 | 0xC000_0602 | 3 => "SIGABRT",
        0xC000_013A => "SIGINT",
        0xC000_0017 => return CrashKind::OutOfMemory,
        _ => return CrashKind::ExitCode { code },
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
        let kind = |script: &str| kind_of(status(script).into(), false);
        assert_eq!(kind("kill -SEGV $$"), Some(signal("SIGSEGV")));
        assert_eq!(kind("exit 3"), Some(CrashKind::ExitCode { code: 3 }));
        assert_eq!(kind("exit 0"), None);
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
