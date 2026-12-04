//! The crash reporter: turns the journals of ended or near-limit processes
//! into crash captures, within the per-group crash limit (`crash_limit`).

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use reproit_record::{Capture, CrashKind, CrashSource, ErrorIdentity, OperationId};

use super::seal::{self, JournalKey};
use super::{HowEnded, Memory, Record, Recovered, crash_captures_with, scan, scan_with};
use crate::buffer::{Process, Recorder, now_ms};
use crate::crash_limit::{CrashLimit, SEALED_GROUP};
use crate::memory::{self, Cgroup, Pressure};

/// What `report_ended` found in the journals of ended processes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ended {
    /// Journals of processes that ended without a clean exit.
    pub journals: usize,
    /// Crash captures queued for upload.
    pub queued: usize,
    /// Unfinished operations that the crash limit held back.
    pub limited: usize,
}

impl Ended {
    /// The one log line of a crash, after a prefix that names the process.
    /// Every crash that a reader finds gives a line, also with no capture,
    /// so a crash is never silent (trial 12).
    pub fn summary(&self) -> String {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let held = |n: usize| {
            format!("{n} held back by the crash limit (one capture per crash group per minute)")
        };
        match (self.queued, self.limited) {
            (0, 0) => "no operation was in flight, so there is no crash capture".to_owned(),
            (0, limited) => format!("no crash capture: {}", held(limited)),
            (queued, 0) => format!("{queued} crash capture{}", plural(queued)),
            (queued, limited) => {
                format!(
                    "{queued} crash capture{}, {}",
                    plural(queued),
                    held(limited)
                )
            }
        }
    }
}

/// Turns journals into crash captures and uploads them, through the sink
/// from `reproit.toml` (the same lookup as the SDKs). The app's pressure
/// watch borrows the app's recorder.
pub struct CrashReporter<R: Borrow<Recorder> = Recorder> {
    pub(crate) dir: PathBuf,
    pub(crate) recorder: R,
    /// Operations reported for memory pressure, per live journal.
    reported: HashMap<PathBuf, HashSet<OperationId>>,
    /// Opens the journals of this supervisor or process.
    key: Option<JournalKey>,
    /// One crash capture per group per interval, across process restarts.
    limit: Mutex<CrashLimit>,
}

impl CrashReporter {
    /// The reporter of `reproit run`, which reads the journals that `key`
    /// seals. The supervisor gives `key` to its child.
    pub fn from_environment(dir: &Path, key: JournalKey) -> Result<CrashReporter, String> {
        // Journals carry their own revision.
        let recorder = Recorder::configured("0000000", "", "", Process::Supervisor)?;
        Ok(CrashReporter::new(dir.to_path_buf(), recorder, Some(key)))
    }
}

impl<R: Borrow<Recorder>> CrashReporter<R> {
    pub(crate) fn new(dir: PathBuf, recorder: R, key: Option<JournalKey>) -> Self {
        CrashReporter {
            limit: Mutex::new(CrashLimit::new(&dir)),
            dir,
            recorder,
            reported: HashMap::new(),
            key,
        }
    }

    /// The process of each journal that can be locked ended as `kind`. Queues
    /// one `crashed` capture for each unfinished operation not reported for
    /// pressure, one per group, and deletes the journal. A journal whose key
    /// is gone gives one sealed crash object instead (`sealed_crash`), which
    /// the CLI opens. Returns what it found, for the one log line of a crash.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> Ended {
        let (mut ended, recorder) = (Ended::default(), self.recorder.borrow());
        let mut sealed_away = |bytes: &[u8]| {
            let Some(objects) = super::sealed_crash::objects(bytes, recorder) else {
                return false;
            };
            ended.journals += 1;
            // The route of a sealed operation is sealed too, so all of them
            // are one group. A refused journal is still deleted.
            if objects.is_empty() {
                return true;
            }
            if !self.admit(SEALED_GROUP) {
                ended.limited += objects.len();
                return true;
            }
            let uploader = recorder.uploader();
            ended.queued += (objects.into_iter().take(1))
                .filter(|(name, json)| uploader.submit(name.clone(), json))
                .count();
            true
        };
        let found = scan_with(&self.dir, true, self.key.as_ref(), &mut sealed_away);
        // A clean journal gives no capture: it was not read past its header.
        for (path, mut recovered) in found {
            ended.journals += usize::from(!recovered.clean);
            let limit = &mut recovered.meta.memory_limit_bytes;
            *limit = limit.or(memory.limit_bytes);
            let reported = self.reported.get(&path);
            let how = (CrashSource::Crashed, kind, memory.peak_bytes, reported);
            let captures = self.captures(recovered, how, &mut ended.limited);
            ended.queued += recorder.submit_all(captures);
        }
        ended
    }

    /// Memory use reached the threshold. Queues one `memory_pressure` capture
    /// for each unfinished operation of the live journals not reported yet,
    /// one per group. The app also marks them in its own journal, so its
    /// next start does not report them again as crashes.
    pub fn report_pressure(&mut self, memory: Memory) -> usize {
        let (mut queued, recorder) = (0, self.recorder.borrow());
        for (path, mut recovered) in scan(&self.dir, false, self.key.as_ref()) {
            recovered.meta.memory_limit_bytes = memory.limit_bytes;
            let reported = self.reported.entry(path).or_default();
            recovered
                .unfinished
                .retain(|item| reported.insert(item.operation.id.clone()));
            for item in &recovered.unfinished {
                let id = item.operation.id.clone();
                recorder.journal_write(|| Record::Pressure { id });
            }
            let (source, kind) = (CrashSource::MemoryPressure, &CrashKind::OutOfMemory);
            let how = (source, kind, memory.peak_bytes, None);
            let mut limited = 0;
            let captures = self.captures(recovered, how, &mut limited);
            queued += recorder.submit_all(captures);
        }
        queued
    }

    /// Waits at most `limit` for the queued uploads, then spools the rest.
    pub fn finish(self, limit: Duration) {
        self.recorder.borrow().uploader().drain(limit);
    }

    /// The captures that the crash limit admits. `limited` counts the ones
    /// it held back.
    fn captures(
        &self,
        recovered: Recovered,
        how: HowEnded<'_>,
        limited: &mut usize,
    ) -> Vec<Capture> {
        let assemble = |startup, earlier, target, incomplete| {
            (self.recorder.borrow()).assemble(startup, earlier, target, incomplete)
        };
        let mut admit = |error: &ErrorIdentity| {
            let admitted = self.admit(&error.key());
            *limited += usize::from(!admitted);
            admitted
        };
        crash_captures_with(recovered, how, &assemble, &mut admit)
    }

    fn admit(&self, group: &str) -> bool {
        // A poisoned lock still holds a usable limit.
        let mut limit = self
            .limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        limit.admit(group, now_ms())
    }
}

impl Recorder {
    /// Starts the thread that reports memory pressure as `reproit run` does,
    /// on Linux with a cgroup v2 memory limit. Both SDKs call it once in
    /// record mode.
    pub fn watch_memory(&'static self) {
        let supervisor_key = std::env::var_os(seal::ENV_KEY);
        if let Some(group) = own_group(supervisor_key.as_deref(), Cgroup::of_self) {
            let sleep = |poll| -> Option<()> {
                std::thread::sleep(poll);
                None
            };
            self.watch_memory_of(group, sleep);
        }
    }

    /// `watch_memory` for `group`, until `wait` gives a value. A failure
    /// gives one warning and ends the watch, and never reaches the app.
    pub(crate) fn watch_memory_of<T: Send + 'static>(
        &'static self,
        group: Cgroup,
        wait: impl FnMut(Duration) -> Option<T> + Send + 'static,
    ) -> Option<std::thread::JoinHandle<Option<T>>> {
        let (dir, key) = self
            .journal_spec
            .as_ref()
            .map(|s| (s.0.clone(), s.3.clone()))?;
        let mut pressure = Pressure::new(group.limit_bytes()?);
        let mut reporter = CrashReporter::new(dir, self, Some(key));
        let watch = move || {
            catch_unwind(AssertUnwindSafe(|| {
                memory::watch(&group, &mut pressure, wait, |memory| {
                    reporter.report_pressure(memory);
                })
            }))
            .map_err(|_| eprintln!("reproit: memory pressure reports are off after a failure"))
            .ok()
        };
        let thread = std::thread::Builder::new().name("reproit-memory".into());
        let spawned = thread.spawn(watch);
        spawned
            .map_err(|_| eprintln!("reproit: memory pressure reports are off: no thread"))
            .ok()
    }
}

/// The cgroup whose memory pressure the app reports. None under `reproit
/// run`, whose supervisor reports it, so one episode gives one report. Only
/// the supervisor gives the app `REPROIT_JOURNAL_KEY` (`supervisor_key`).
pub(super) fn own_group(
    supervisor_key: Option<&std::ffi::OsStr>,
    group: impl FnOnce() -> Option<Cgroup>,
) -> Option<Cgroup> {
    supervisor_key.is_none().then(group).flatten()
}
