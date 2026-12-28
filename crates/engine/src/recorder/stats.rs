//! The health counters of record mode, which the CLI prints and the sink keeps.

use std::collections::BTreeMap;

use reproit_record::Protocol;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordStats {
    pub captures: u64,
    pub dropped_ambiguous: u64,
    pub dropped_unattributed: u64,
    pub dropped_too_large: u64,
    /// Failed ops dropped because a proxy stopped recording a connection while they ran.
    pub dropped_incomplete: u64,
    pub sink_errors: u64,
    /// Control frames that the engine could not read. A refused `end` also counts in
    /// `dropped_incomplete`.
    pub bad_frames: u64,
    /// Files deleted from the sink folder or Cloud cache to keep it under `[store] max_bytes`.
    pub evicted: u64,
    pub ops_started: u64,
    /// Ops that were open when their shim connection closed. Each one becomes a
    /// `process_crashed` capture unless it is ambiguous or too large.
    pub crashed: u64,
    /// Ops that were open when the shim connection closed after `reproit proxy` passed a stop
    /// signal to the app. The app ended on that signal, so they are not crash captures.
    pub dropped_at_stop: u64,
    /// Failures not written because a failure of the same shape was captured within
    /// `[record] cooldown_secs`.
    pub suppressed_duplicates: u64,
    /// Requests on a `[record] ignore_paths` path. They open no op and write no capture.
    pub ignored_requests: u64,
    /// Successful requests written as `success` captures with their response: the samples under
    /// `[record] sample_success_cooldown_secs` and the tail captures that `flush_trace` wrote.
    pub sampled_success: u64,
    /// Untagged calls that made 2 or more operations ambiguous, so the warning can name them.
    pub ambiguous_by_protocol: BTreeMap<Protocol, u64>,
}

impl RecordStats {
    /// Adds the counts of another record process.
    pub(crate) fn add(&mut self, other: Self) {
        // Each field is named, so that a new counter cannot be left out.
        let Self {
            captures,
            dropped_ambiguous,
            dropped_unattributed,
            dropped_too_large,
            dropped_incomplete,
            sink_errors,
            bad_frames,
            evicted,
            ops_started,
            crashed,
            dropped_at_stop,
            suppressed_duplicates,
            ignored_requests,
            sampled_success,
            ambiguous_by_protocol,
        } = other;
        self.captures += captures;
        self.dropped_ambiguous += dropped_ambiguous;
        self.dropped_unattributed += dropped_unattributed;
        self.dropped_too_large += dropped_too_large;
        self.dropped_incomplete += dropped_incomplete;
        self.sink_errors += sink_errors;
        self.bad_frames += bad_frames;
        self.evicted += evicted;
        self.ops_started += ops_started;
        self.crashed += crashed;
        self.dropped_at_stop += dropped_at_stop;
        self.suppressed_duplicates += suppressed_duplicates;
        self.ignored_requests += ignored_requests;
        self.sampled_success += sampled_success;
        for (protocol, n) in ambiguous_by_protocol {
            *self.ambiguous_by_protocol.entry(protocol).or_default() += n;
        }
    }
}
