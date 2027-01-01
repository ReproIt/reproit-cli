//! Replay mode: serves recorded replies to the proxies and recorded ticks to the shim, and notes
//! the first divergence.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{
    Answer, Body, Call, CallKey, Capture, Effect, EngineMsg, HttpRequest, Mode, OpId, Outcome,
    Protocol, Ticks, TraceLink,
};
use serde::Serialize;
use tokio::sync::watch;

use crate::matcher::{KeyedCall, Lookup, Matcher, Phase};
use crate::{Control, Hider, TxEquivalent};

/// The first call that replay had no reply for.
#[derive(Clone, Debug, Serialize)]
pub struct Divergence {
    pub actual: KeyedCall,
    pub expected: Option<KeyedCall>,
    /// The number of `expected` in the capture, from 1, with the startup calls first.
    #[serde(skip)]
    pub at_call: Option<usize>,
    /// The app made the call before the replayed request or job began.
    pub startup: bool,
    /// The command that supplies the missing reply: `reproit <id> --answer <key> answer.json`.
    pub answer: String,
    /// The same with a minimal reply for the protocol of the call, to edit and run:
    /// `reproit <id> --answer '<key>=<json>'`.
    pub answer_template: String,
}

impl Divergence {
    /// The divergence with the secrets of both calls masked. `actual` is a live call that no
    /// redaction has seen, so every output of a divergence takes this form.
    #[must_use]
    pub fn masked(mut self, hider: &Hider) -> Self {
        hider.call(&mut self.actual.call);
        if let Some(expected) = &mut self.expected {
            hider.call(&mut expected.call);
        }
        hider.known(&mut self.answer_template);
        self
    }
}

struct State {
    matcher: Matcher,
    phase: Phase,
    divergence: Option<Divergence>,
}

pub struct Replayer {
    op_id: OpId,
    ticks: Ticks,
    /// The recorded payload of a job capture, for `runOp` in replay.
    payload: Option<Body>,
    metadata: Vec<(String, String)>,
    state: Mutex<State>,
    outcome: watch::Sender<Option<Outcome>>,
}

impl Replayer {
    #[must_use]
    pub fn new(capture: Capture, answers: BTreeMap<CallKey, Answer>) -> Arc<Self> {
        Self::with(capture, answers, false)
    }

    /// Replays an exported capture: a placeholder in a recorded call stands for any text.
    #[must_use]
    pub fn portable(capture: Capture, answers: BTreeMap<CallKey, Answer>) -> Arc<Self> {
        Self::with(capture, answers, true)
    }

    fn with(capture: Capture, answers: BTreeMap<CallKey, Answer>, portable: bool) -> Arc<Self> {
        Arc::new(Self {
            op_id: capture.op_id.clone(),
            ticks: capture.ticks.clone(),
            payload: capture.is_job().then(|| capture.inbound().1.clone()),
            metadata: capture.job.as_ref().map(|job| job.metadata.clone()).unwrap_or_default(),
            state: Mutex::new(State {
                matcher: Matcher::new(capture, answers, portable),
                phase: Phase::Boot,
                divergence: None,
            }),
            outcome: watch::Sender::new(None),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic elsewhere must not stop replay from answering the proxies.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The outcome of the replayed request, or `None` when it did not end within `timeout`.
    pub async fn wait_end(&self, timeout: Duration) -> Option<Outcome> {
        let mut rx = self.outcome.subscribe();
        let outcome =
            tokio::time::timeout(timeout, rx.wait_for(Option::is_some)).await.ok()?.ok()?;
        outcome.clone()
    }

    /// The op of the replayed request or job.
    #[must_use]
    pub fn op_id(&self) -> &OpId {
        &self.op_id
    }

    /// True when the app made every call of the recorded request and used each answer. The check of
    /// a pooled connection is no such call. A process
    /// that served other requests before can skip a call that it keeps the reply of, and then a
    /// defect on that path does not show.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        let state = self.state();
        state.matcher.all_effects_used() && state.matcher.unmatched_answers().is_empty()
    }

    /// True once the shim started the replayed request or job.
    #[must_use]
    pub fn started(&self) -> bool {
        self.state().phase != Phase::Boot
    }

    /// True while the replayed request or job runs.
    #[must_use]
    pub fn running(&self) -> bool {
        self.state().phase == Phase::Op
    }

    #[must_use]
    pub fn divergence(&self) -> Option<Divergence> {
        self.state().divergence.clone()
    }

    /// The recorded op-phase effects that the app never made, for the write diff.
    #[must_use]
    pub fn unused_effects(&self) -> Vec<KeyedCall> {
        self.state().matcher.unused_effects()
    }

    /// How many calls the app made that replay served from the capture or from an answer.
    #[must_use]
    pub fn calls_served(&self) -> usize {
        self.state().matcher.calls_served()
    }

    /// The transaction commands that replay matched in another spelling, for a note in the report.
    #[must_use]
    pub fn tx_equivalents(&self) -> Vec<TxEquivalent> {
        self.state().matcher.tx_equivalents().to_vec()
    }

    /// The keys of answers that the app never asked for.
    #[must_use]
    pub fn unmatched_answers(&self) -> Vec<CallKey> {
        self.state().matcher.unmatched_answers()
    }
}

impl Hub for Replayer {
    fn attribute(&self, _protocol: Protocol, _tag: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }

    fn record(&self, _attribution: Attribution, _effect: Effect, _support: bool) {}

    fn replay(&self, call: &Call) -> Option<Replayed> {
        let mut state = self.state();
        let phase = state.phase;
        let call = &state.matcher.comparable(call);
        match state.matcher.lookup(phase, call) {
            Lookup::Hit(replayed) => Some(replayed),
            Lookup::Miss { expected, at_call } => {
                if phase != Phase::Ended && state.divergence.is_none() {
                    let key = call.key();
                    state.divergence = Some(Divergence {
                        answer: state.matcher.answer_command(&key),
                        answer_template: state.matcher.answer_template_command(call),
                        startup: phase == Phase::Boot,
                        actual: KeyedCall { key, call: call.clone() },
                        expected: expected.map(|boxed| *boxed),
                        at_call,
                    });
                }
                None
            }
        }
    }

    fn replay_setup(&self, call: &Call) -> Option<Replayed> {
        let mut state = self.state();
        let phase = state.phase;
        let call = &state.matcher.comparable(call);
        let Lookup::Hit(replayed) = state.matcher.lookup(phase, call) else { return None };
        Some(replayed)
    }

    fn tx_defaults_changed(&self) {
        self.state().matcher.tx_defaults_changed();
    }
}

impl Control for Replayer {
    fn mode(&self) -> Mode {
        Mode::Replay
    }

    fn start(&self, op: OpId, _req: HttpRequest, _link: TraceLink) -> EngineMsg {
        if op != self.op_id {
            // Health checks and other requests run with the real clock and random source.
            return EngineMsg::Ticks { ticks: Ticks::default(), payload: None, metadata: vec![] };
        }
        let mut state = self.state();
        if state.phase == Phase::Boot {
            state.phase = Phase::Op;
        } else if self.payload.is_some() {
            // Worker processes that each import the jobs would share one set of replies.
            let message = "another process already runs the replayed job".to_owned();
            return EngineMsg::Error { message };
        }
        EngineMsg::Ticks {
            ticks: self.ticks.clone(),
            payload: self.payload.clone(),
            metadata: self.metadata.clone(),
        }
    }

    fn end(&self, op: OpId, outcome: Outcome, _ticks: Ticks) -> EngineMsg {
        if op == self.op_id {
            self.state().phase = Phase::Ended;
            self.outcome.send_if_modified(|current| {
                let first = current.is_none();
                if first {
                    *current = Some(outcome);
                }
                first
            });
        }
        EngineMsg::OK
    }
}
