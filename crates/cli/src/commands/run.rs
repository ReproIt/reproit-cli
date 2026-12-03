//! `reproit run -- <command>`: runs the app as a child, passes stop requests
//! to it, and exits with its exit code. When the child crashes, the journal's
//! unfinished operations become crash captures. On Linux it also watches the
//! cgroup memory and reports pressure before an out-of-memory kill.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Command, ExitCode};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use reproit_engine::journal::seal::{self, JournalKey};
use reproit_engine::journal::{self, CrashReporter, Ended, Memory};
use reproit_engine::memory::Cgroup;
use reproit_record::CrashKind;
use reproit_record::limits::UPLOAD_DRAIN;

use crate::crash::{self, Ending};
use crate::error::CliError;
use crate::pressure::Pressure;
use crate::supervise;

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
    let Some((program, program_args)) = args.command.split_first() else {
        return Err(CliError::Usage("missing command after --".into()));
    };
    // The journal key lives only in this process and its child, so a
    // journal left on disk opens only while this supervisor runs.
    let key = JournalKey::random()
        .map_err(|error| warn(&format!("crash reports are off: {error}")))
        .ok();
    let reporter = key
        .clone()
        .map(|key| CrashReporter::from_environment(&journal::dir(), key));
    let mut reporter = reporter
        .transpose()
        .map_err(|error| warn(&format!("crash reports are off: {error}")))
        .ok()
        .flatten();
    let group = Cgroup::of_self();
    let oom_kills_before = group.as_ref().and_then(Cgroup::oom_kills);
    let limit_bytes = group.as_ref().and_then(Cgroup::limit_bytes);
    let mut command = Command::new(program);
    command.args(program_args);
    match &key {
        Some(key) => command.env(seal::ENV_KEY, key.to_hex()),
        // The child makes its own key, which no supervisor knows.
        None => command.env_remove(seal::ENV_KEY),
    };
    let spawned = supervise::spawn(&mut command);
    let endings = spawned.unwrap_or_else(|error| {
        eprintln!("error: cannot start {program}: {error}");
        // The shell convention: 127 when the program is not found, else 126.
        let found = error.kind() != std::io::ErrorKind::NotFound;
        std::process::exit(if found { 126 } else { 127 });
    });
    let mut pressure = limit_bytes.map(Pressure::new);
    let ending = match (&group, &mut pressure) {
        (Some(group), Some(pressure)) => watch(&endings, group, pressure, |memory| {
            guard(&mut reporter, |r| r.report_pressure(memory));
        }),
        _ => endings.recv().expect("the wait thread sends the ending"),
    };
    let peak_bytes = group.as_ref().and_then(Cgroup::peak_bytes);
    let memory = Memory {
        limit_bytes,
        peak_bytes: peak_bytes.or(pressure.map(|p| p.peak_bytes)),
    };
    let oom_kills_after = group.as_ref().and_then(Cgroup::oom_kills);
    let out_of_memory = oom_kills_before.is_some() && oom_kills_after > oom_kills_before;
    if let Some(kind) = crash::kind_of(ending, out_of_memory) {
        guard(&mut reporter, |r| {
            let ended = r.report_ended(&kind, memory);
            eprintln!("reproit run: {}", crash_line(&kind, ended));
        });
    }
    let finished = reporter.map(|r| catch_unwind(AssertUnwindSafe(|| r.finish(UPLOAD_DRAIN))));
    if matches!(finished, Some(Err(_))) {
        warn("crash report upload failed");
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
        let current = group.current_bytes();
        if current.is_some_and(|bytes| pressure.observe(bytes)) {
            on_pressure(Memory {
                limit_bytes: group.limit_bytes(),
                peak_bytes: Some(pressure.peak_bytes),
            });
        }
    }
}

/// Runs one reporter call. A reporter that panics is dropped, so it can
/// never stop the child or change the exit code.
fn guard<T>(reporter: &mut Option<CrashReporter>, call: impl FnOnce(&mut CrashReporter) -> T) {
    let Some(active) = reporter else { return };
    if catch_unwind(AssertUnwindSafe(|| call(active))).is_err() {
        warn("crash reports are off after a reporter failure");
        *reporter = None;
    }
}

/// The one line of every crash that the supervisor sees, also with no
/// capture: a crash is never silent (trial 12).
fn crash_line(kind: &CrashKind, ended: Ended) -> String {
    let how = match kind {
        CrashKind::Signal { name } => name.clone(),
        CrashKind::ExitCode { code } => format!("exit code {code}"),
        CrashKind::OutOfMemory => "out of memory".to_owned(),
        CrashKind::Unknown => "an unknown cause".to_owned(),
    };
    let what = if ended.journals == 0 {
        let dir = journal::dir();
        format!(
            "it left no journal in {}, so there is no crash capture",
            dir.display()
        )
    } else {
        ended.summary()
    };
    format!("the app ended with {how}: {what}")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crash::kind_of as crash_kind;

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
