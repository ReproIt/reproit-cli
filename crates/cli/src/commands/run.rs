//! `reproit run -- <command>`: runs the app as a child, passes stop requests
//! to it, and exits with its exit code. When the child crashes, the journal's
//! unfinished operations become crash captures. On Linux it also watches the
//! cgroup memory and reports pressure before an out-of-memory kill.

use std::panic::AssertUnwindSafe;
use std::process::{Command, ExitCode};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use reproit_engine::journal::{self, CrashReporter, Memory};
use reproit_record::CrashKind;
use reproit_record::limits::UPLOAD_DRAIN;

use reproit_engine::memory::Cgroup;

use crate::crash;
use crate::error::CliError;
use crate::pressure::Pressure;
use crate::supervise::{self, Ending};

/// Each read of `memory.current` makes the kernel flush per-CPU counters,
/// about 150 us of CPU on a 20-core host. Every 50 ms costs about 0.35%
/// of one core and still sees growth of 1 GiB/s within 50 MiB.
const MEMORY_POLL: Duration = Duration::from_millis(50);

#[derive(clap::Args, Debug)]
pub struct Args {
    /// The command and its arguments, after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

pub fn run(args: &Args) -> Result<ExitCode, CliError> {
    // Before any thread starts, so every thread inherits the signal mask.
    supervise::prepare();
    let (program, program_args) = args
        .command
        .split_first()
        .ok_or_else(|| CliError::Usage("missing command after --".into()))?;
    let mut reporter = CrashReporter::from_environment(&journal::dir())
        .map_err(|error| warn(&format!("crash reports are off: {error}")))
        .ok();
    let group = Cgroup::of_self();
    let oom_kills_before = group.as_ref().and_then(Cgroup::oom_kills);
    let limit_bytes = group.as_ref().and_then(Cgroup::limit_bytes);
    let endings = match supervise::spawn(Command::new(program).args(program_args)) {
        Ok(endings) => endings,
        Err(error) => {
            eprintln!("error: cannot start {program}: {error}");
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            std::process::exit(code);
        }
    };
    let mut pressure = limit_bytes.map(Pressure::new);
    let ending = match (&group, &mut pressure) {
        (Some(group), Some(pressure)) => watch(&endings, group, pressure, |memory| {
            guard(&mut reporter, |reporter| {
                reporter.report_pressure(memory);
            });
        }),
        _ => endings.recv().expect("the wait thread sends the ending"),
    };
    let memory = Memory {
        limit_bytes,
        peak_bytes: group
            .as_ref()
            .and_then(Cgroup::peak_bytes)
            .or(pressure.map(|pressure| pressure.peak_bytes)),
    };
    let out_of_memory = group
        .as_ref()
        .and_then(Cgroup::oom_kills)
        .zip(oom_kills_before)
        .is_some_and(|(after, before)| after > before);
    if let Some(kind) = crash_kind(ending, out_of_memory) {
        guard(&mut reporter, |reporter| {
            reporter.report_ended(&kind, memory);
        });
    }
    if let Some(reporter) = reporter {
        let finished = std::panic::catch_unwind(AssertUnwindSafe(|| reporter.finish(UPLOAD_DRAIN)));
        if finished.is_err() {
            warn("crash report upload failed");
        }
    }
    std::process::exit(exit_code(ending));
}

/// Waits for the child and polls memory use meanwhile. `on_pressure` runs
/// once per pressure episode.
fn watch(
    endings: &Receiver<Ending>,
    group: &Cgroup,
    pressure: &mut Pressure,
    mut on_pressure: impl FnMut(Memory),
) -> Ending {
    loop {
        match endings.recv_timeout(MEMORY_POLL) {
            Ok(ending) => return ending,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("the wait thread ended without a result"),
        }
        let Some(current) = group.current_bytes() else {
            continue;
        };
        if pressure.observe(current) {
            on_pressure(Memory {
                limit_bytes: group.limit_bytes(),
                peak_bytes: Some(pressure.peak_bytes),
            });
        }
    }
}

/// Runs one reporter call. A reporter that panics is dropped, so it can
/// never stop the child or change the exit code.
fn guard(reporter: &mut Option<CrashReporter>, call: impl FnOnce(&mut CrashReporter)) {
    let Some(active) = reporter else { return };
    if std::panic::catch_unwind(AssertUnwindSafe(|| call(active))).is_err() {
        warn("crash reports are off after a reporter failure");
        *reporter = None;
    }
}

fn warn(message: &str) {
    eprintln!("reproit run: warning: {message}");
}

/// The shell convention: a child killed by signal N gives 128 + N.
fn exit_code(ending: Ending) -> i32 {
    match ending {
        Ending::Code(code) => code,
        #[cfg(unix)]
        Ending::Signal(signal) => 128 + signal,
    }
}

/// The crash kind to report, or `None` for a clean exit.
fn crash_kind(ending: Ending, out_of_memory: bool) -> Option<CrashKind> {
    if ending == Ending::Code(0) {
        return None;
    }
    if out_of_memory {
        return Some(CrashKind::OutOfMemory);
    }
    Some(match ending {
        #[cfg(unix)]
        Ending::Signal(signal) => CrashKind::Signal {
            name: crash::signal_name(signal),
        },
        #[cfg(windows)]
        Ending::Code(code) => crash::windows_kind(code.cast_unsigned()),
        #[cfg(unix)]
        Ending::Code(code) => CrashKind::ExitCode { code },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn signal(name: &str) -> CrashKind {
        CrashKind::Signal { name: name.into() }
    }

    #[test]
    fn a_clean_exit_reports_nothing() {
        assert_eq!(crash_kind(Ending::Code(0), false), None);
        assert_eq!(crash_kind(Ending::Code(0), true), None);
    }

    #[test]
    fn a_failing_exit_reports_its_code_or_out_of_memory() {
        let kind = crash_kind(Ending::Code(42), false);
        assert_eq!(kind, Some(CrashKind::ExitCode { code: 42 }));
        assert_eq!(
            crash_kind(Ending::Code(1), true),
            Some(CrashKind::OutOfMemory)
        );
        assert_eq!(exit_code(Ending::Code(42)), 42);
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_gives_its_portable_name_and_128_plus_its_number() {
        assert_eq!(
            crash_kind(Ending::Signal(libc::SIGSEGV), false),
            Some(signal("SIGSEGV"))
        );
        assert_eq!(
            crash_kind(Ending::Signal(libc::SIGKILL), true),
            Some(CrashKind::OutOfMemory)
        );
        assert_eq!(exit_code(Ending::Signal(libc::SIGKILL)), 137);
        assert_eq!(exit_code(Ending::Signal(libc::SIGTERM)), 143);
    }

    /// The pressure path against a fake cgroup directory: one report per
    /// episode while the child runs.
    #[test]
    fn memory_pressure_is_reported_once_per_episode() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        write("memory.max", "1000\n");
        write("memory.current", "100\n");
        let group = Cgroup::at(dir.path());
        let (sender, endings) = std::sync::mpsc::channel();
        let readings = ["899", "900", "990", "899", "950", "100"];
        let feeder = std::thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                for reading in readings {
                    write("memory.current", reading);
                    std::thread::sleep(MEMORY_POLL * 4);
                }
                sender.send(Ending::Code(3)).unwrap();
            });
            let mut reports = Vec::new();
            let mut pressure = Pressure::new(1000);
            let ending = watch(&endings, &group, &mut pressure, |memory| {
                reports.push(memory);
            });
            (feeder.join(), ending, reports)
        });
        let (joined, ending, reports) = feeder;
        joined.unwrap();
        assert_eq!(ending, Ending::Code(3));
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert_eq!(reports[0].limit_bytes, Some(1000));
        assert_eq!(reports[0].peak_bytes, Some(900));
        assert_eq!(reports[1].peak_bytes, Some(990));
    }
}
