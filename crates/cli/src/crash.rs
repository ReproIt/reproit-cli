//! How a replayed app ended, as a portable crash kind, so a crash recorded
//! on Linux compares with a replay on macOS or Windows.

use std::process::ExitStatus;

use reproit_engine::memory::ENV_REPLAY_LIMIT;
use reproit_record::limits::MEMORY_PRESSURE_PERCENT;
use reproit_record::{Crash, CrashKind};

/// Replay gives the app the recorded memory limit of a crash (decision 291).
pub fn replay_env(crash: Option<&Crash>) -> Option<(&'static str, String)> {
    let limit_bytes = crash?.memory_limit_bytes?;
    Some((ENV_REPLAY_LIMIT, limit_bytes.to_string()))
}

/// Why a crash target that ran past its bound did not crash.
pub fn not_reached(crash: Option<&Crash>) -> String {
    match crash.map(|crash| crash.memory_limit_bytes) {
        Some(Some(limit)) => format!(
            "\nreplay applied the recorded memory limit of {limit} bytes, and the app did not \
             reach {MEMORY_PRESSURE_PERCENT}% of it: it still grows, or it runs on without more \
             memory"
        ),
        Some(None) => "\nno memory limit was recorded, so replay ran the app with no limit".into(),
        None => String::new(),
    }
}

/// `None` for exit code 0.
pub fn kind_of(status: ExitStatus) -> Option<CrashKind> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        let name = signal_name(signal);
        return Some(CrashKind::Signal { name });
    }
    // On Windows the code is the full 32-bit value.
    Some(match status.code().unwrap_or(1) {
        0 => return None,
        code if cfg!(windows) => windows_kind(code.cast_unsigned()),
        code => CrashKind::ExitCode { code },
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
        let kind = |script: &str| kind_of(status(script));
        assert_eq!(kind("kill -SEGV $$"), Some(signal("SIGSEGV")));
        assert_eq!(kind("exit 3"), Some(CrashKind::ExitCode { code: 3 }));
        assert_eq!(kind("exit 0"), None);
        assert_eq!(signal_name(libc::SIGABRT), "SIGABRT");
        assert_eq!(signal_name(libc::SIGBUS), "SIGBUS");
        assert_eq!(signal_name(64), "SIG64");
    }

    #[test]
    fn replay_hands_the_app_the_recorded_limit_and_names_why_it_ran_on() {
        assert_eq!((replay_env(None), not_reached(None)), (None, String::new()));
        let mut crash = Crash {
            source: reproit_record::CrashSource::Crashed,
            kind: CrashKind::Unknown,
            memory_limit_bytes: None,
            peak_memory_bytes: None,
        };
        assert_eq!(replay_env(Some(&crash)), None);
        assert!(not_reached(Some(&crash)).contains("no memory limit was recorded"));
        crash.memory_limit_bytes = Some(512 << 20);
        let env = (ENV_REPLAY_LIMIT, "536870912".to_owned());
        assert_eq!(replay_env(Some(&crash)), Some(env));
        assert!(not_reached(Some(&crash)).contains("limit of 536870912 bytes"));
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
