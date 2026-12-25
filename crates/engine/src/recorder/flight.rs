//! The operations in flight, and the calls that belong to no single one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use reproit_record::{Call, CallKey, Effect, HttpRequest, OpId, TraceLink};
use tokio::sync::Notify;

const MAX_SUPPORT: usize = 1_000;

/// Why the effects of an op are not complete. The later one is worse.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Gap {
    /// The app gave up a call before its whole reply. A crash leaves such calls too.
    Unanswered,
    /// A proxy could not record a call that the app made.
    Lost,
}

pub(super) struct InFlight {
    pub request: HttpRequest,
    pub link: TraceLink,
    pub effects: Vec<Effect>,
    /// Calls attributed to the op whose reply is not recorded yet.
    pub open_calls: usize,
    pub ambiguous: bool,
    pub too_large: bool,
    pub gap: Option<Gap>,
    /// Body bytes of the request and the effects, counted in `State::bytes`.
    pub bytes: usize,
    /// Told when the last open call ends.
    pub settled: Arc<Notify>,
}

impl InFlight {
    pub fn new(request: HttpRequest, link: TraceLink) -> Self {
        Self {
            request,
            link,
            effects: Vec::new(),
            open_calls: 0,
            ambiguous: false,
            too_large: false,
            gap: None,
            bytes: 0,
            settled: Arc::default(),
        }
    }

    pub fn call_ended(&mut self) {
        self.open_calls = self.open_calls.saturating_sub(1);
        if self.open_calls == 0 {
            self.settled.notify_one();
        }
    }

    pub fn has_gap(&mut self, gap: Gap) {
        self.gap = self.gap.max(Some(gap));
    }

    /// Drops the effects of an op that can no longer become a capture and frees their bytes.
    pub fn give_up(&mut self, total: &mut usize) {
        self.too_large = true;
        self.effects = Vec::new();
        *total -= self.bytes;
        self.bytes = 0;
    }
}

/// By key and Postgres messages: a Bind and a Parse of one statement have the same key, and a
/// driver that gets the reply of the other waits without end.
type SupportId = (CallKey, String);

#[derive(Default)]
pub(super) struct State {
    pub in_flight: HashMap<OpId, InFlight>,
    /// Ops that ended with open calls and wait a moment for the replies. No new call goes to
    /// them, and they make no other op ambiguous.
    pub ending: HashMap<OpId, InFlight>,
    /// The sum of `InFlight::bytes`, at most `Recorder::budget`.
    pub bytes: usize,
    pub started: bool,
    pub boot: Vec<Effect>,
    pub support: BTreeMap<SupportId, Effect>,
    /// Prepares whose SQL has a literal, which can be a value of a request. A capture gets one
    /// only when its op runs the same SQL: the statement was prepared before on that connection.
    pub prepared: HashMap<SupportId, Effect>,
    /// Ignored requests in flight. Their calls are dropped on purpose, not unattributed.
    pub ignored: HashSet<OpId>,
}

impl State {
    /// The op that a call belongs to, also when it has ended and waits for that call.
    pub fn flight_mut(&mut self, op: &OpId) -> Option<&mut InFlight> {
        self.in_flight.get_mut(op).or_else(|| self.ending.get_mut(op))
    }

    pub fn add_support(&mut self, effect: Effect) {
        let id = support_id(&effect);
        if self.support.len() < MAX_SUPPORT || self.support.contains_key(&id) {
            self.support.insert(id, effect);
        }
    }

    /// Keeps the prepare `effect`. When there are too many, any other goes, because request
    /// values can make each one different.
    pub fn add_prepared(&mut self, effect: Effect) {
        let id = support_id(&effect);
        if self.prepared.len() >= MAX_SUPPORT && !self.prepared.contains_key(&id) {
            let any = self.prepared.keys().next().cloned();
            any.and_then(|any| self.prepared.remove(&any));
        }
        self.prepared.insert(id, effect);
    }

    /// The support of a capture whose op made the calls `effects`.
    pub fn support_for(&self, effects: &[Effect]) -> Vec<Effect> {
        let ran: HashSet<&str> = effects.iter().flat_map(|effect| sql_of(&effect.call)).collect();
        let prepared = self.prepared.values();
        let used = prepared.filter(|p| sql_of(&p.call).iter().all(|sql| ran.contains(sql)));
        self.support.values().chain(used).cloned().collect()
    }
}

fn support_id(effect: &Effect) -> SupportId {
    (effect.key.clone(), effect.call.messages().join(","))
}

fn sql_of(call: &Call) -> Vec<&str> {
    match call {
        Call::Postgres { steps } => steps.iter().map(|step| step.sql.as_str()).collect(),
        Call::Mysql { sql, .. } => vec![sql],
        _ => Vec::new(),
    }
}

/// True for a call that only prepares SQL, without parameter values.
pub(super) fn is_prepare(call: &Call) -> bool {
    match call {
        Call::Postgres { steps } => {
            !steps.is_empty() && steps.iter().all(|step| !step.execute && step.params.is_empty())
        }
        Call::Mysql { sql, execute, .. } => !execute && !sql.is_empty(),
        _ => false,
    }
}
