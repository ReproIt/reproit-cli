//! What the proxies tell record mode: where a call goes, its reply, and how a call without one
//! ended. The state lives in `flight`.

use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{Call, Effect, OpId, Protocol};

use super::flight::{Calls, Gap, InFlight, State, is_prepare};
use super::{MAX_BOOT, Recorder};

impl Recorder {
    fn end_call(&self, attribution: Attribution, mark: impl FnOnce(&mut InFlight)) {
        if let Attribution::Op(op) = attribution
            && let Some(flight) = self.state().flight_mut(&op)
        {
            mark(flight);
            flight.call_ended();
        }
    }
}

impl Hub for Recorder {
    fn attribute(&self, protocol: Protocol, tag: Option<&OpId>) -> Attribution {
        let mut state = self.state();
        let ignored = match tag {
            Some(op) => state.ignored.contains(op),
            None => state.in_flight.is_empty() && !state.ignored.is_empty(),
        };
        let attribution = match tag {
            Some(op) if state.in_flight.contains_key(op) => Attribution::Op(op.clone()),
            Some(op) if !ignored && state.not_waiting > 0 && state.may_start(op) => {
                let expired = state.add_early(op);
                self.count(|s| s.dropped_unattributed += expired);
                Attribution::Op(op.clone())
            }
            Some(_) => Attribution::Dropped,
            // The call can be from an op whose `start` is still on its way.
            None if state.not_waiting > 0 => {
                state.untagged_call();
                self.count(|s| *s.ambiguous_by_protocol.entry(protocol).or_default() += 1);
                return Attribution::Dropped;
            }
            None => match state.in_flight.len() {
                // A probe before the first op can be the source, and boot is in every capture.
                0 if !state.started && state.ignored.is_empty() => Attribution::Boot,
                0 => Attribution::Dropped,
                // An ignored request can be the source too, so the call could be from either.
                1 if state.ignored.is_empty() => {
                    let op = state.in_flight.keys().next().cloned();
                    op.map_or(Attribution::Dropped, Attribution::Op)
                }
                _ => {
                    state.in_flight.values_mut().for_each(|flight| flight.ambiguous = true);
                    self.count(|s| *s.ambiguous_by_protocol.entry(protocol).or_default() += 1);
                    return Attribution::Dropped;
                }
            },
        };
        if state.started && state.calls != Calls::Untagged {
            state.calls = if tag.is_some() { Calls::Tagged } else { Calls::Untagged };
        }
        if let Attribution::Op(op) = &attribution
            && let Some(flight) = state.taking_calls(op)
        {
            flight.open_calls += 1;
        }
        drop(state);
        if attribution == Attribution::Dropped && !ignored {
            self.count(|s| s.dropped_unattributed += 1);
        }
        attribution
    }

    fn is_open(&self, op: &OpId) -> bool {
        let state = self.state();
        let known = state.in_flight.contains_key(op) || state.ignored.contains(op);
        known || state.early.contains_key(op)
    }

    fn record(&self, attribution: Attribution, effect: Effect, support: bool) {
        let mut state = self.state();
        if support {
            state.add_support(effect);
            return;
        }
        if is_prepare(&effect.call) {
            // Before the first op the SQL is of the app, not of a request.
            if attribution == Attribution::Boot {
                state.add_support(effect.clone());
            } else {
                state.add_prepared(effect.clone());
            }
        }
        match attribution {
            Attribution::Op(op) => {
                let State { in_flight, ending, early, bytes, .. } = &mut *state;
                let early = early.get_mut(&op).map(|(_, flight)| flight);
                if let Some(flight) = in_flight.get_mut(&op).or(ending.get_mut(&op)).or(early) {
                    flight.call_ended();
                    let size = effect.body_bytes();
                    let fits = flight.effects.len() < self.limits.max_effects
                        && *bytes + size <= self.budget();
                    if fits && !flight.too_large {
                        flight.effects.push(effect);
                        flight.bytes += size;
                        *bytes += size;
                    } else if !flight.too_large {
                        flight.give_up(bytes);
                    }
                }
            }
            Attribution::Boot => {
                if state.boot.len() < MAX_BOOT {
                    state.boot.push(effect);
                }
            }
            Attribution::Dropped => {}
        }
    }

    fn release(&self, attribution: Attribution) {
        self.end_call(attribution, |_| ());
    }

    fn release_unanswered(&self, attribution: Attribution) {
        self.end_call(attribution, |flight| flight.has_gap(Gap::Unanswered));
    }

    fn release_lost(&self, attribution: Attribution) {
        self.end_call(attribution, |flight| flight.has_gap(Gap::Lost));
    }

    fn lost(&self) {
        let mut state = self.state();
        if state.not_waiting > 0 {
            state.untagged_call();
        }
        let State { in_flight, ending, .. } = &mut *state;
        let flights = in_flight.values_mut().chain(ending.values_mut());
        flights.for_each(|flight| flight.has_gap(Gap::Lost));
    }

    fn replay(&self, _call: &Call) -> Option<Replayed> {
        None
    }
}
