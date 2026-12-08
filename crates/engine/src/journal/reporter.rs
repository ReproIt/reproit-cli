//! Turns the journals of ended or near-limit processes into crash captures,
//! within the per-group crash limit (`crash_limit`).

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use reproit_record::{Capture, CrashSource, ErrorIdentity, OperationId};

use super::seal::JournalKey;
use super::{HowEnded, Memory, Record, Recovered, crash_captures_with, scan};
use crate::buffer::{Recorder, now_ms};
use crate::crash_limit::{CrashLimit, SEALED_GROUP};
use crate::memory::{self, Cgroup, Pressure};

/// What `report_ended` found in the journals of ended processes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ended {
    /// Journals of processes that ended without a clean exit.
    pub journals: usize,
    pub queued: usize,
    /// Unfinished operations that the crash limit held back.
    pub limited: usize,
    /// Unfinished operations that the ended process already gave a
    /// `memory_pressure` capture, as before an out-of-memory kill. They were
    /// in flight, so the line must not say that none was (decision 315).
    pub reported: usize,
}

impl Ended {
    /// The one log line of a crash. Every crash gives a line, also with no
    /// capture, so a crash is never silent (trial 12).
    pub fn summary(&self) -> String {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let captures = |n: usize| format!("{n} crash capture{}", plural(n));
        let held = |n: usize| {
            format!("{n} held back by the crash limit (one capture per crash group per minute)")
        };
        let reported = |n: usize| {
            format!(
                "{n} operation{} in flight already had a memory_pressure capture before the end",
                plural(n)
            )
        };
        let mut parts = Vec::new();
        if self.limited > 0 {
            parts.push(held(self.limited));
        }
        if self.reported > 0 {
            parts.push(reported(self.reported));
        }
        match (self.queued, parts.is_empty()) {
            (0, true) => "no operation was in flight, so there is no crash capture".to_owned(),
            (0, false) if self.reported == 0 => format!("no crash capture: {}", parts.join(", ")),
            (0, false) => format!("no new crash capture: {}", parts.join(", ")),
            (queued, true) => captures(queued),
            (queued, false) => format!("{}, {}", captures(queued), parts.join(", ")),
        }
    }
}

/// Turns journals into crash captures and uploads them through the sink of
/// `reproit.toml`. The start owns the recorder, and the pressure watch
/// borrows it.
pub struct CrashReporter<R: Borrow<Recorder> = Recorder> {
    pub(crate) dir: PathBuf,
    pub(crate) recorder: R,
    /// Operations reported for memory pressure, per live journal.
    reported: HashMap<PathBuf, HashSet<OperationId>>,
    key: Option<JournalKey>,
    /// Kept across process restarts.
    limit: Mutex<CrashLimit>,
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

    /// The process of each journal that can be locked has ended. Queues one
    /// `crashed` capture per unfinished operation with no pressure mark, one
    /// per group, and deletes the journal. A journal whose key is gone
    /// gives one sealed crash object instead.
    pub fn report_ended(&self) -> Ended {
        let (mut ended, recorder) = (Ended::default(), self.recorder.borrow());
        let mut sealed_away = |bytes: &[u8]| {
            let Some(found) = super::sealed_crash::found(bytes, recorder) else {
                return false;
            };
            let objects = found.objects;
            ended.journals += 1;
            ended.reported += found.reported;
            // A sealed route is one group. A refused journal is still deleted.
            if objects.is_empty() {
                return true;
            }
            if !self.admit(SEALED_GROUP) {
                ended.limited += objects.len();
                return true;
            }
            let uploader = recorder.uploader();
            ended.queued += (objects.into_iter().take(1))
                .filter(|(name, json)| uploader.submit(name.clone(), json, false))
                .count();
            true
        };
        let found = scan(&self.dir, true, self.key.as_ref(), &mut sealed_away);
        // A clean journal gives no capture: it was not read past its header.
        // A pressure report of the ended process left a mark in its journal.
        for (_, recovered) in found {
            ended.journals += usize::from(!recovered.clean);
            ended.reported += recovered.reported;
            let how = (CrashSource::Crashed, None, None);
            let captures = self.captures(recovered, how, &mut ended.limited);
            ended.queued += recorder.submit_all(captures, false);
        }
        ended
    }

    /// Writes one `memory_pressure` capture per unfinished operation of the
    /// live journals not reported yet, one per group, to the spool. Then the
    /// app marks them in its journal, so its next start does not report them
    /// as crashes. The kernel can kill the app at any moment, and a mark
    /// before the capture is on disk loses the capture and the crash.
    pub fn report_pressure(&mut self, memory: Memory) -> usize {
        let (mut queued, recorder) = (0, self.recorder.borrow());
        for (path, mut recovered) in scan(&self.dir, false, self.key.as_ref(), &mut |_| false) {
            recovered.meta.memory_limit_bytes = memory.limit_bytes;
            let reported = self.reported.entry(path).or_default();
            (recovered.unfinished).retain(|item| reported.insert(item.operation.id.clone()));
            let ids = (recovered.unfinished.iter()).map(|item| item.operation.id.clone());
            let ids: Vec<_> = ids.collect();
            let how = (CrashSource::MemoryPressure, memory.peak_bytes, None);
            let captures = self.captures(recovered, how, &mut 0);
            let count = captures.len();
            let spooled = recorder.submit_all(captures, true);
            queued += spooled;
            // With no mark, a kill still gives a crash capture at the next start.
            for id in ids.into_iter().filter(|_| spooled == count) {
                recorder.journal_write(|| Record::Pressure { id });
            }
        }
        queued
    }

    /// The captures that the crash limit admits. `held` counts the others.
    fn captures(&self, recovered: Recovered, how: HowEnded<'_>, held: &mut usize) -> Vec<Capture> {
        let id = |label| self.recorder.borrow().capture_id(label);
        let mut admit = |error: &ErrorIdentity| {
            let admitted = self.admit(&error.key());
            *held += usize::from(!admitted);
            admitted
        };
        crash_captures_with(recovered, how, &id, &mut admit)
    }

    fn admit(&self, group: &str) -> bool {
        // A poisoned lock still holds a usable limit.
        let mut limit = (self.limit.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        limit.admit(group, now_ms())
    }
}

impl Recorder {
    /// Reports memory pressure on Linux with a cgroup v2 memory limit.
    /// `before_report` runs before each report: an SDK that queues journal
    /// records writes them there, so the captures hold them (decision 216).
    pub fn watch_memory(&'static self, before_report: impl FnMut() + Send + 'static) {
        if let Some(group) = Cgroup::from_env().or_else(Cgroup::of_self) {
            let sleep = |poll| -> Option<()> {
                std::thread::sleep(poll);
                None
            };
            self.watch_memory_of(group, sleep, before_report);
        }
    }

    /// Watches until `wait` gives a value. A failure gives one warning and
    /// ends the watch, and never reaches the app.
    pub(crate) fn watch_memory_of<T: Send + 'static>(
        &'static self,
        group: Cgroup,
        wait: impl FnMut(Duration) -> Option<T> + Send + 'static,
        mut before_report: impl FnMut() + Send + 'static,
    ) -> Option<std::thread::JoinHandle<Option<T>>> {
        let (dir, _, _, key) = self.journal_spec.clone()?;
        let mut pressure = Pressure::new(group.limit_bytes()?);
        let mut reporter = CrashReporter::new(dir, self, Some(key));
        let watch = move || {
            catch_unwind(AssertUnwindSafe(|| {
                memory::watch(&group, &mut pressure, wait, |memory| {
                    before_report();
                    reporter.report_pressure(memory);
                })
            }))
            .map_err(|_| eprintln!("reproit: memory pressure reports are off after a failure"))
            .ok()
        };
        let thread = std::thread::Builder::new().name("reproit-memory".into());
        let no_thread = |_| eprintln!("reproit: memory pressure reports are off: no thread");
        thread.spawn(watch).map_err(no_thread).ok()
    }
}
