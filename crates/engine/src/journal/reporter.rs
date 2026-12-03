//! The crash reporter: turns the journals of ended or near-limit processes
//! into crash captures, within the per-group crash limit (`crash_limit`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use reproit_record::{Capture, CrashKind, CrashSource, ErrorIdentity, OperationId};

use super::seal::JournalKey;
use super::{HowEnded, Memory, Recovered, crash_captures_with, scan, scan_with, sealed_crash};
use crate::buffer::{Recorder, now_ms};
use crate::crash_limit::{CrashLimit, SEALED_GROUP};

/// Turns journals into crash captures and uploads them, through the sink
/// from `reproit.toml` (the same lookup as the SDKs).
pub struct CrashReporter {
    pub(crate) dir: PathBuf,
    pub(crate) recorder: Recorder,
    /// Operations reported for memory pressure, per live journal.
    reported: HashMap<PathBuf, HashSet<OperationId>>,
    /// Opens the journals of this supervisor or process.
    key: Option<JournalKey>,
    /// One crash capture per group per interval, across process restarts.
    limit: Mutex<CrashLimit>,
}

impl CrashReporter {
    pub(crate) fn new(dir: PathBuf, recorder: Recorder, key: Option<JournalKey>) -> Self {
        CrashReporter {
            limit: Mutex::new(CrashLimit::new(&dir)),
            dir,
            recorder,
            reported: HashMap::new(),
            key,
        }
    }

    /// The reporter of `reproit run`, which reads the journals that `key`
    /// seals. The supervisor gives `key` to its child.
    pub fn from_environment(dir: &Path, key: JournalKey) -> Result<CrashReporter, String> {
        // Journals carry their own revision.
        let recorder = Recorder::configured("0000000", "", "")?;
        Ok(CrashReporter::new(dir.to_path_buf(), recorder, Some(key)))
    }

    /// The process of each journal that can be locked ended as `kind`. Queues
    /// one `crashed` capture for each unfinished operation not reported for
    /// pressure, one per group, and deletes the journal. A journal whose key
    /// is gone gives one sealed crash object instead (`sealed_crash`), which
    /// the CLI opens. Returns the number queued.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> usize {
        let mut sealed = 0;
        let mut sealed_away = |bytes: &[u8]| {
            let Some(objects) = sealed_crash::objects(bytes, &self.recorder) else {
                return false;
            };
            // The route of a sealed operation is sealed too, so all of them
            // are one group. A refused journal is still deleted.
            if !self.admit(SEALED_GROUP) {
                return true;
            }
            let uploader = self.recorder.uploader();
            sealed += (objects.into_iter().take(1))
                .filter(|(name, json)| uploader.submit(name.clone(), json))
                .count();
            true
        };
        let mut queued = 0;
        // A clean journal gives no capture: it was not read past its header.
        for (path, mut recovered) in scan_with(&self.dir, true, self.key.as_ref(), &mut sealed_away)
        {
            let limit = &mut recovered.meta.memory_limit_bytes;
            *limit = limit.or(memory.limit_bytes);
            let reported = self.reported.get(&path);
            let how = (CrashSource::Crashed, kind, memory.peak_bytes, reported);
            queued += self.recorder.submit_all(self.captures(recovered, how));
        }
        queued + sealed
    }

    /// Memory use reached the threshold. Queues one `memory_pressure` capture
    /// for each unfinished operation of the live journals not reported yet,
    /// one per group.
    pub fn report_pressure(&mut self, memory: Memory) -> usize {
        let mut queued = 0;
        for (path, mut recovered) in scan(&self.dir, false, self.key.as_ref()) {
            recovered.meta.memory_limit_bytes = memory.limit_bytes;
            let reported = self.reported.entry(path).or_default();
            recovered
                .unfinished
                .retain(|item| reported.insert(item.operation.id.clone()));
            let (source, kind) = (CrashSource::MemoryPressure, &CrashKind::OutOfMemory);
            let how = (source, kind, memory.peak_bytes, None);
            queued += self.recorder.submit_all(self.captures(recovered, how));
        }
        queued
    }

    /// Waits at most `limit` for the queued uploads, then spools the rest.
    pub fn finish(self, limit: Duration) {
        self.recorder.uploader().drain(limit);
    }

    fn captures(&self, recovered: Recovered, how: HowEnded<'_>) -> Vec<Capture> {
        let assemble = |startup, earlier, target, incomplete| {
            self.recorder.assemble(startup, earlier, target, incomplete)
        };
        let mut admit = |error: &ErrorIdentity| self.admit(&error.key());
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
