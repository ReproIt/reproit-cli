//! The shim control events of record mode: operation start, end, and the close of ops that are
//! still open when the app exits. The state lives in the parent module.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use reproit_record::{
    Body, CaptureStatus, EngineMsg, HttpRequest, Mode, OpId, Outcome, SkipReason, Ticks, TraceLink,
};

use super::flight::{Calls, Gap, InFlight};
use super::{MAX_IN_FLIGHT, REPLY_WAIT, Recorder};
use crate::{Closing, Control};

impl Recorder {
    fn ignore(&self, op: OpId) -> EngineMsg {
        let mut state = self.state();
        state.drop_early(&op);
        if state.ignored.len() < MAX_IN_FLIGHT {
            state.ignored.insert(op);
        }
        drop(state);
        self.count(|s| s.ignored_requests += 1);
        EngineMsg::OK
    }

    /// Gives the open calls of an op that ends a moment for their replies, for example the error
    /// report that the failed request itself sent in the background, or the other half of a
    /// `Promise.all`. A call that has no reply by then is missing from the capture, which is
    /// dropped as incomplete. False when no call is open or nothing can wait.
    fn await_open_calls(&self, op: &OpId, outcome: &Outcome, ticks: &Ticks) -> bool {
        let runtime = tokio::runtime::Handle::try_current().ok();
        let (Some(recorder), Some(runtime)) = (self.me.upgrade(), runtime) else { return false };
        let settled = {
            let mut state = self.state();
            let waits =
                |f: &InFlight| f.open_calls > 0 && !(f.ambiguous || f.too_large || f.gap.is_some());
            if state.ending.len() >= MAX_IN_FLIGHT || !state.in_flight.get(op).is_some_and(waits) {
                return false;
            }
            let Some(flight) = state.in_flight.remove(op) else { return false };
            let settled = Arc::clone(&flight.settled);
            state.ending.insert(op.clone(), flight);
            settled
        };
        self.shared.ending.fetch_add(1, Ordering::AcqRel);
        let (op, outcome, ticks) = (op.clone(), outcome.clone(), ticks.clone());
        runtime.spawn(async move {
            // A call that was done before the end left a permit, so one wake proves nothing.
            let all_done = async {
                while recorder.state().ending.get(&op).is_some_and(|f| f.open_calls > 0) {
                    settled.notified().await;
                }
            };
            let _ = tokio::time::timeout(REPLY_WAIT, all_done).await;
            let capture = recorder.assemble(op, outcome, ticks, CaptureStatus::Failed);
            recorder.spawn_save(capture);
            recorder.shared.end_done();
        });
        true
    }
}

impl Control for Recorder {
    fn mode(&self) -> Mode {
        Mode::Record
    }

    /// The op of a refused `end` leaves the ops in flight. Else it would take the calls of later
    /// requests, and only the close of the app would count it.
    fn refused(&self, ended: Option<OpId>, why: &str) {
        let lost = ended.is_some_and(|op| {
            let mut state = self.state();
            state.ignored.remove(&op);
            state.end(&op);
            let flight = state.in_flight.remove(&op);
            state.bytes -= flight.as_ref().map_or(0, |f| f.bytes);
            flight.is_some()
        });
        self.count(|s| {
            s.bad_frames += 1;
            s.dropped_incomplete += u64::from(lost);
        });
        self.shared.warn_frame(&self.redactor, lost, why);
    }

    fn start(&self, op: OpId, mut req: HttpRequest, link: TraceLink) -> EngineMsg {
        // The request still runs. With no op in flight it can neither be ambiguous nor
        // make another op ambiguous, and its `end` finds no op and writes nothing.
        if self.ignores(&req.target) {
            return self.ignore(op);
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
                let flight = InFlight { too_large, bytes, ..InFlight::new(req, link) };
                state.open(op, flight);
            }
        }
        self.count(|s| s.ops_started += 1);
        EngineMsg::Ok { capture_response, no_wait: false }
    }

    /// Only an app whose calls all had a tag so far, and only under load, where an untagged call
    /// is ambiguous anyway. A response that the engine can want needs the reply to each start.
    fn may_not_wait(&self, held: bool) -> bool {
        let wants_no_response = self.sampler.get().is_none() && self.tail.get().is_none();
        let mut state = self.state();
        let allowed = state.calls == Calls::Tagged
            && (held || wants_no_response && state.in_flight.len() > 1);
        state.not_waiting += usize::from(allowed && !held);
        allowed
    }

    /// An untagged call can be from this op, and came while nobody knew the op.
    fn did_not_wait(&self, op: &OpId, held: bool) {
        let mut state = self.state();
        if (!held || state.calls == Calls::Untagged)
            && let Some(flight) = state.in_flight.get_mut(op)
        {
            flight.has_gap(Gap::Lost);
        }
    }

    fn waits_again(&self) {
        let mut state = self.state();
        state.not_waiting = state.not_waiting.saturating_sub(1);
        if state.not_waiting == 0 {
            // No `start` is on its way now, so these calls are of ops that ended.
            let late: Vec<OpId> = state.early.keys().cloned().collect();
            let calls: u64 = late.iter().map(|op| state.drop_early(op)).sum();
            for op in &late {
                state.end(op);
            }
            drop(state);
            self.count(|s| s.dropped_unattributed += calls);
        }
    }

    /// The request runs with a tracked op that is already too large or lost. So its calls go to
    /// this op or are ambiguous, never to another request in flight, and its failure is counted.
    fn skip(&self, op: OpId, target: &str, reason: SkipReason) -> EngineMsg {
        if self.ignores(target) {
            return self.ignore(op);
        }
        let mut state = self.state();
        state.started = true;
        if state.in_flight.len() < MAX_IN_FLIGHT {
            let request = HttpRequest {
                method: String::new(),
                target: String::new(),
                headers: Vec::new(),
                body: Body::default(),
            };
            let flight = InFlight {
                too_large: reason == SkipReason::TooLarge,
                gap: (reason == SkipReason::Unreadable).then_some(Gap::Lost),
                ..InFlight::new(request, TraceLink::default())
            };
            state.open(op, flight);
        }
        drop(state);
        self.count(|s| s.ops_started += 1);
        EngineMsg::OK
    }

    fn end(&self, op: OpId, outcome: Outcome, ticks: Ticks) -> EngineMsg {
        // Only an op that can become a capture is worth a wait.
        if (outcome.is_failure() || outcome.response.is_some())
            && self.await_open_calls(&op, &outcome, &ticks)
        {
            return EngineMsg::OK;
        }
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
            self.await_replies(&open, REPLY_WAIT).await;
            for op in open {
                if !self.state().in_flight.contains_key(&op) {
                    continue;
                }
                if self.shared.stopping.load(Ordering::Acquire) {
                    let mut state = self.state();
                    state.end(&op);
                    state.in_flight.remove(&op);
                    drop(state);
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
