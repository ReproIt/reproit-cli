//! The crash journal: open operations and recent finished operations in a
//! memory-mapped file, so they outlive a process that crashes.
//!
//! This is the interface the supervisor (`reproit run`) and the SDKs use. The
//! implementation follows.

use std::path::{Path, PathBuf};
use std::time::Duration;

use reproit_record::CrashKind;

/// The journal directory variable.
pub const ENV_DIR: &str = "REPROIT_JOURNAL_DIR";

/// `REPROIT_JOURNAL_DIR`, or `.reproit/journal` in the working directory.
pub fn dir() -> PathBuf {
    std::env::var_os(ENV_DIR)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(".reproit").join("journal"), PathBuf::from)
}

/// Memory figures from the cgroup, when the process has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub limit_bytes: Option<u64>,
    pub peak_bytes: Option<u64>,
}

/// Turns journals into crash captures and uploads them, through the sink
/// from `reproit.toml` (the same lookup as the SDKs).
pub struct CrashReporter {
    dir: PathBuf,
}

impl CrashReporter {
    pub fn from_environment(dir: &Path) -> Result<CrashReporter, String> {
        Ok(CrashReporter {
            dir: dir.to_path_buf(),
        })
    }

    /// The process that owned each unlocked journal has ended as `kind`.
    /// Queues one `crashed` capture for each unfinished operation, then
    /// deletes the journal. Returns the number of captures queued.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> usize {
        let _ = (&self.dir, kind, memory);
        0
    }

    /// Memory use reached the threshold. Queues one `memory_pressure` capture
    /// for each unfinished operation in the live journals that was not
    /// reported before. Returns the number of captures queued.
    pub fn report_pressure(&self, memory: Memory) -> usize {
        let _ = (&self.dir, memory);
        0
    }

    /// Waits at most `limit` for the queued uploads, then writes the rest to
    /// the spool.
    pub fn finish(self, limit: Duration) {
        let _ = limit;
    }
}
