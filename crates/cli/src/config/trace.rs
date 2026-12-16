//! `[trace]`: multi-service traces and tail capture.

use anyhow::{Result, bail, ensure};
use serde::Deserialize;

use super::is_service_name;

/// Multi-service traces. See "Traces, jobs, and forced captures" in docs/protocol.md.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Trace {
    /// The service name in captures. Default: the name of the project folder.
    pub service: Option<String>,
    /// `host` or `host:port` of the services that this app calls and that record too. Calls to
    /// them carry the trace headers. The shim gets them in `REPROIT_INTERNAL_HOSTS`.
    pub internal_hosts: Vec<String>,
    /// How long a traced 2xx request stays in memory, so that a failure elsewhere in its trace
    /// can still capture it. 0 turns tail capture off.
    pub tail_capture_secs: u64,
    /// The memory that the tail buffer may hold, in MiB.
    pub tail_buffer_mb: u64,
}

const MAX_TAIL_SECS: u64 = 300;
const MAX_TAIL_BUFFER_MB: u64 = 1_024;

impl Default for Trace {
    fn default() -> Self {
        Self { service: None, internal_hosts: Vec::new(), tail_capture_secs: 0, tail_buffer_mb: 32 }
    }
}

impl Trace {
    /// # Errors
    /// A setting is out of range or not a valid name or host.
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = self.service.as_ref().filter(|n| !is_service_name(n)) {
            bail!("[trace] service = {name:?} must be 1 to 64 of A-Z a-z 0-9 _ . -");
        }
        let bad_host = |h: &&String| h.is_empty() || h.contains([',', ' ', '/']);
        if let Some(host) = self.internal_hosts.iter().find(bad_host) {
            bail!("[trace] internal_hosts entry {host:?} is not a host or host:port");
        }
        let secs = self.tail_capture_secs;
        ensure!(secs <= MAX_TAIL_SECS, "[trace] tail_capture_secs = {secs} must be at most 300");
        let mb = self.tail_buffer_mb;
        ensure!(
            (1..=MAX_TAIL_BUFFER_MB).contains(&mb),
            "[trace] tail_buffer_mb = {mb} must be 1 to 1024"
        );
        Ok(())
    }
}
