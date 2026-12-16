//! Replay matching. Pure and deterministic: a call takes the first unused recorded effect with
//! its key, in recorded order, so the result never depends on thread timing.

use std::collections::BTreeMap;

use reproit_proxy::Replayed;
use reproit_record::{Answer, Call, CallKey, Capture, Effect};
use serde::Serialize;

/// Where replay is relative to the replayed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Before the replayed request starts: calls match `boot`.
    Boot,
    /// While the replayed request runs: calls match `effects`.
    Op,
    /// After the replayed request ends: calls still match `effects`, and a miss is no divergence.
    Ended,
}

/// A call with its key, as it appears in a divergence report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyedCall {
    pub key: CallKey,
    pub call: Call,
}

/// The result of one lookup.
impl From<&Effect> for KeyedCall {
    fn from(effect: &Effect) -> Self {
        Self { key: effect.key.clone(), call: effect.call.clone() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Hit(Replayed),
    /// No reply. `expected` is the first unused effect of the same protocol in the phase list.
    Miss {
        expected: Option<Box<KeyedCall>>,
    },
}

/// Tracks which recorded effects replay has used.
#[derive(Clone, Debug)]
pub struct Matcher {
    capture: Capture,
    answers: BTreeMap<CallKey, Answer>,
    boot_used: Vec<bool>,
    effects_used: Vec<bool>,
}

impl Matcher {
    #[must_use]
    pub fn new(capture: Capture, answers: BTreeMap<CallKey, Answer>) -> Self {
        // An `--answer` replaces an answer that the capture holds for the same key.
        let mut all = capture.parsed_answers();
        all.extend(answers);
        Self {
            boot_used: vec![false; capture.boot.len()],
            effects_used: vec![false; capture.effects.len()],
            capture,
            answers: all,
        }
    }

    #[must_use]
    pub fn capture(&self) -> &Capture {
        &self.capture
    }

    /// The reply for `call` in `phase`, in protocol order: an `--answer`, the first unused
    /// effect of the phase list, then a reusable support effect.
    pub fn lookup(&mut self, phase: Phase, call: &Call) -> Lookup {
        let key = call.key();
        if let Some(answer) = self.answers.get(&key) {
            return Lookup::Hit(Replayed::Answer(answer.clone()));
        }
        let (list, used) = match phase {
            Phase::Boot => (&self.capture.boot, &mut self.boot_used),
            Phase::Op | Phase::Ended => (&self.capture.effects, &mut self.effects_used),
        };
        let found = list.iter().zip(used.iter()).position(|(e, used)| !*used && e.key == key);
        if let Some(index) = found {
            used[index] = true;
            return Lookup::Hit(Replayed::Recorded(list[index].reply.clone()));
        }
        if let Some(effect) = self.capture.support.iter().find(|e| e.key == key) {
            return Lookup::Hit(Replayed::Recorded(effect.reply.clone()));
        }
        let protocol = call.protocol();
        let expected = list
            .iter()
            .zip(used.iter())
            .find(|(effect, used)| !**used && effect.call.protocol() == protocol)
            .map(|(effect, _)| Box::new(KeyedCall::from(effect)));
        Lookup::Miss { expected }
    }

    /// The recorded op-phase effects that replay never used, in recorded order.
    #[must_use]
    pub fn unused_effects(&self) -> Vec<KeyedCall> {
        let pairs = self.capture.effects.iter().zip(&self.effects_used);
        pairs.filter(|(_, used)| !**used).map(|(e, _)| KeyedCall::from(e)).collect()
    }

    /// The `reproit` command that gives replay a reply for `key`.
    #[must_use]
    pub fn answer_command(&self, key: &CallKey) -> String {
        format!("reproit {} --answer {key} answer.json", self.capture.id)
    }
}
