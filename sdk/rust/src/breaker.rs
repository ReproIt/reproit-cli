//! The circuit breaker for an engine that accepts frames and does not answer them. Without it,
//! each request would wait for the whole budget.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// How long requests and jobs run without Repro It after the engine missed one deadline.
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
enum State {
    #[default]
    Closed,
    /// No op waits for the engine until this time. The first op after it is the probe.
    Open(Instant),
    /// The probe waits for the engine. All other ops run without it.
    Probing,
}

#[derive(Default)]
pub(crate) struct Breaker(Mutex<State>);

/// The right of one op to wait for the engine.
pub(crate) struct Permit<'a> {
    breaker: &'a Breaker,
    probe: bool,
}

impl Breaker {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` means that the op must run without Repro It.
    pub fn admit(&self) -> Option<Permit<'_>> {
        let mut state = self.state();
        let probe = match *state {
            State::Closed => false,
            State::Open(until) if Instant::now() >= until => true,
            State::Open(_) | State::Probing => return None,
        };
        if probe {
            *state = State::Probing;
        }
        Some(Permit { breaker: self, probe })
    }

    pub fn is_closed(&self) -> bool {
        matches!(*self.state(), State::Closed)
    }

    /// Opens the breaker after a missed deadline outside the start of an op.
    pub fn trip(&self) {
        Permit { breaker: self, probe: false }.settle(true);
    }
}

impl Permit<'_> {
    /// Reports whether the engine missed the deadline. A refused connection is not `hung`: it
    /// costs nothing, so the next op can try again.
    pub fn settle(mut self, hung: bool) {
        let probe = std::mem::take(&mut self.probe);
        let mut state = self.breaker.state();
        // Only the probe changes a breaker that is open, so that ops that still wait from before
        // cannot make the cooldown longer.
        if probe || matches!(*state, State::Closed) {
            *state = if hung { State::Open(Instant::now() + COOLDOWN) } else { State::Closed };
        }
    }
}

impl Drop for Permit<'_> {
    /// The app dropped the probe before it had a result, so the next op is the probe.
    fn drop(&mut self) {
        if self.probe {
            *self.breaker.state() = State::Open(Instant::now());
        }
    }
}
