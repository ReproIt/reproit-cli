//! The shim control events of record mode: operation start, end, and the close of ops that are
//! still open when the app exits. The state lives in the parent module.

use std::sync::atomic::Ordering;

use reproit_record::{
    Body, CaptureStatus, EngineMsg, HttpRequest, Mode, OpId, Outcome, Ticks, TraceLink,
};

use super::{CRASH_REPLY_WAIT, InFlight, MAX_IN_FLIGHT, Recorder};
use crate::{Closing, Control};

impl Control for Recorder {
    fn mode(&self) -> Mode {
        Mode::Record
    }

    fn start(&self, op: OpId, mut req: HttpRequest, link: TraceLink) -> EngineMsg {
        // The request still runs. With no op in flight it can neither be ambiguous nor
        // make another op ambiguous, and its `end` finds no op and writes nothing.
        if self.ignores(&req.target) {
            let mut state = self.state();
            if state.ignored.len() < MAX_IN_FLIGHT {
                state.ignored.insert(op);
            }
            self.count(|s| s.ignored_requests += 1);
            return EngineMsg::OK;
        }
        let capture_response = self.wants_response(&req, &link);
        {
            let mut state = self.state();
            state.started = true;
            if state.in_flight.len() < MAX_IN_FLIGHT {
                let size = req.body.len();
                // Past the budget the op is still tracked, so that its calls are attributed
                // and its failure is counted as too large, but it holds no body.
                let too_large = state.bytes + size > self.budget();
                let bytes = if too_large { 0 } else { size };
                if too_large {
                    req.body = Body::default();
                }
                state.bytes += bytes;
                let flight = InFlight {
                    request: req,
                    link,
                    effects: Vec::new(),
                    open_calls: 0,
                    ambiguous: false,
                    too_large,
                    lost: false,
                    bytes,
                };
                state.in_flight.insert(op, flight);
            }
        }
        self.count(|s| s.ops_started += 1);
        EngineMsg::Ok { capture_response }
    }

    fn end(&self, op: OpId, outcome: Outcome, ticks: Ticks) -> EngineMsg {
        self.spawn_save(self.assemble(op, outcome, ticks, CaptureStatus::Failed));
        EngineMsg::OK
    }

    /// Each op still in flight becomes a capture from the calls the proxies gave it, after a
    /// bounded wait for replies still on the wire. The shim sends ticks only with `end`, so the
    /// capture has none and replay uses the real sources.
    fn closed(&self, open: Vec<OpId>) -> Closing<'_> {
        // Count as a pending write while ops leave `in_flight`, so that `flush` after `settle`
        // also waits for the captures made here.
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        for op in &open {
            self.state().ignored.remove(op);
        }
        Box::pin(async move {
            self.await_replies(&open, CRASH_REPLY_WAIT).await;
            for op in open {
                if !self.state().in_flight.contains_key(&op) {
                    continue;
                }
                if self.shared.stopping.load(Ordering::Acquire) {
                    self.state().in_flight.remove(&op);
                    self.count(|s| s.dropped_at_stop += 1);
                    continue;
                }
                self.count(|s| s.crashed += 1);
                let outcome = Outcome::process_crashed();
                let status = CaptureStatus::ProcessCrashed;
                self.spawn_save(self.assemble(op, outcome, Ticks::default(), status));
            }
            self.shared.write_done();
        })
    }
}
