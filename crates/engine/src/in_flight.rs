//! Calls in flight, for their pending records (decisions 240 and 246). A
//! call that starts costs a clone and a map insert. The disk thread writes
//! the pending record, with the start time, only for a call that is still
//! in flight at its tick. So most calls never get one, and none is
//! redacted twice.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use reproit_record::{Call, EffectKind, OperationId};

use crate::buffer::{Recorder, now_ms};
use crate::journal;

/// Calls in flight at most. A call beyond it gets no pending record.
const IN_FLIGHT_CALLS: usize = 4096;

#[derive(Default)]
pub(crate) struct InFlight {
    pub(crate) calls: HashMap<u64, Started>,
}

pub(crate) struct Started {
    operation: OperationId,
    call: Call,
    at_ms: u64,
    written: bool,
}

impl Recorder {
    /// A database, HTTP, cache, or timer call started. The ticket ends it:
    /// pass it to `settled` before the effect record.
    pub fn pending(&self, operation: &OperationId, call: &Call) -> Option<u64> {
        use EffectKind::{Cache, Database, Http, Timer};
        self.journal()?;
        if !matches!(call.kind(), Database | Http | Cache | Timer) {
            return None;
        }
        let ticket = self.next_call.fetch_add(1, Ordering::Relaxed);
        let started = Started {
            operation: operation.clone(),
            call: call.clone(),
            at_ms: now_ms(),
            written: false,
        };
        let mut in_flight = self.in_flight.lock().ok()?;
        if in_flight.calls.len() >= IN_FLIGHT_CALLS {
            return None;
        }
        in_flight.calls.insert(ticket, started);
        Some(ticket)
    }

    /// The call of `ticket` has its result, or the app dropped it. The lock
    /// orders it after a pending record that a tick writes at the same time.
    pub fn settled(&self, ticket: u64) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.calls.remove(&ticket);
        }
    }

    /// The disk thread: writes the pending record of each call in flight
    /// that has none yet.
    pub(crate) fn write_pending(&self) {
        let Some(journal) = self.journal() else {
            return;
        };
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return;
        };
        for started in in_flight.calls.values_mut().filter(|s| !s.written) {
            started.written = true;
            let json = journal::pending_json(&started.operation, &started.call, started.at_ms);
            let json = json
                .as_deref()
                .and_then(|j| self.redacted_effect(j, &started.call));
            if let Some(json) = json {
                journal.write_record(&json, &self.redactor().journal_subjects(&json));
            }
        }
    }
}
