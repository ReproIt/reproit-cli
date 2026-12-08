//! Calls in flight, for their pending records (decisions 240 and 246). A
//! call that starts costs a clone and a map insert. The disk thread writes
//! the pending record, with the start time, only for a call that is still
//! in flight at its tick. So most calls never get one, and none is
//! redacted twice.

use std::sync::atomic::Ordering;

use reproit_record::limits::EFFECTS_PER_OPERATION;
use reproit_record::{Call, EffectKind, OperationId};

use crate::buffer::{Recorder, now_ms};
use crate::journal;

/// Calls in flight at most. A call beyond it gets no pending record.
const IN_FLIGHT_CALLS: usize = 4096;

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
        matches!(call.kind(), Database | Http | Cache | Timer).then_some(())?;
        let ticket = self.next_call.fetch_add(1, Ordering::Relaxed);
        let started = Started {
            operation: operation.clone(),
            call: call.clone(),
            at_ms: now_ms(),
            written: false,
        };
        let mut in_flight = self.in_flight.lock().ok()?;
        (in_flight.len() < IN_FLIGHT_CALLS).then_some(())?;
        in_flight.insert(ticket, started);
        Some(ticket)
    }

    /// The call of `ticket` has its result (`answered`), or the app dropped
    /// it. A dropped call whose pending record is written gets a settled
    /// record, so a crash does not show it as waiting (decision 283). Its
    /// operation keeps it for a cancel (decision 303). The lock orders it
    /// after a pending record that a tick writes at the same time.
    pub fn settled(&self, ticket: u64, answered: bool) {
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return;
        };
        let (started, mut full) = (in_flight.remove(&ticket), false);
        if let (Some(s), Ok(mut state)) = (&started, self.state.lock())
            && let Some(open) = state.open.get_mut(&s.operation)
        {
            // An answer above the effect limit gets no effect record to end
            // the pending record, so it is settled too (trial 33).
            full = open.effects.len() >= EFFECTS_PER_OPERATION;
            if !answered && open.dropped.len() < EFFECTS_PER_OPERATION {
                let waited_ms = now_ms().saturating_sub(s.at_ms);
                open.dropped
                    .push((open.effects.len(), s.call.clone(), waited_ms));
            }
        }
        let started = started.filter(|s| s.written && (!answered || full));
        if let (Some(started), Some(journal)) = (started, self.journal()) {
            let json = journal::settled_json(&started.operation, &started.call);
            self.write_effect(journal, json.as_deref(), &started.call);
        }
    }

    /// The disk thread: writes the pending record of each call in flight
    /// that has none yet.
    pub(crate) fn write_pending(&self) {
        if let Some(journal) = self.journal()
            && let Ok(mut in_flight) = self.in_flight.lock()
        {
            for started in in_flight.values_mut().filter(|s| !s.written) {
                started.written = true;
                let json = journal::pending_json(&started.operation, &started.call, started.at_ms);
                self.write_effect(journal, json.as_deref(), &started.call);
            }
        }
    }
}
