//! The operations in flight, and the calls that belong to no single one.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use reproit_record::{Body, Call, CallKey, Effect, HttpRequest, OpId, TraceLink};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::forgotten::Forgotten;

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

/// Ops whose calls came before their `start`, and how long they wait for it. An op that ended can
/// still make a tagged call, which looks the same and never gets a `start`.
const MAX_EARLY: usize = 4_096;
const EARLY_TTL: Duration = Duration::from_secs(10);

/// The calls of the app since its first op. Only a new process makes an untagged one forgotten.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Calls {
    #[default]
    None,
    Tagged,
    Untagged,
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
    /// Ops that made a call while a shim did not wait, and whose `start` has not come yet.
    pub early: HashMap<OpId, (Instant, InFlight)>,
    /// The order of `early`, oldest first. An entry whose time differs from `early` is stale.
    pub early_order: VecDeque<(Instant, OpId)>,
    /// Shim connections that may send a `start` after the calls of its op.
    pub not_waiting: usize,
    pub calls: Calls,
    /// Ops that ended. A tagged call of one is late, not early.
    pub ended: Forgotten,
    /// Ops whose early calls were given up. A `start` of one makes no capture.
    pub given_up: Forgotten,
    /// Ignored requests in flight. Their calls are dropped on purpose, not unattributed.
    pub ignored: HashSet<OpId>,
}

impl State {
    /// The op that a call belongs to, also when it has ended and waits for that call.
    pub fn flight_mut(&mut self, op: &OpId) -> Option<&mut InFlight> {
        if self.ending.contains_key(op) { self.ending.get_mut(op) } else { self.taking_calls(op) }
    }

    /// The op when a new call can go to it.
    pub fn taking_calls(&mut self, op: &OpId) -> Option<&mut InFlight> {
        self.in_flight.get_mut(op).or(self.early.get_mut(op).map(|(_, flight)| flight))
    }

    /// Puts `flight` in flight, with the calls that came before its `start`.
    pub fn open(&mut self, op: OpId, mut flight: InFlight) {
        if self.given_up.contains(&op) {
            flight.has_gap(Gap::Lost);
        }
        if let Some((_, early)) = self.early.remove(&op) {
            flight.bytes += early.bytes;
            flight.too_large |= early.too_large;
            flight.gap = flight.gap.max(early.gap);
            let (effects, open_calls, settled) = (early.effects, early.open_calls, early.settled);
            flight =
                InFlight { effects, open_calls, settled, ambiguous: early.ambiguous, ..flight };
        }
        self.in_flight.insert(op, flight);
    }

    /// True when a `start` of `op` can still come: it is not in flight and has not ended.
    pub fn may_start(&self, op: &OpId) -> bool {
        !self.ending.contains_key(op) && !self.ended.contains(op)
    }

    /// Notes that `op` has ended.
    pub fn end(&mut self, op: &OpId) {
        self.ended.insert(op);
    }

    /// Makes room for the calls of `op`, whose `start` has not come. Returns the calls that it
    /// gave up.
    pub fn add_early(&mut self, op: &OpId) -> u64 {
        if self.early.contains_key(op) {
            return 0;
        }
        let now = Instant::now();
        let mut expired = Vec::new();
        while let Some((at, oldest)) = self.early_order.front() {
            let live = self.early.get(oldest).is_some_and(|(since, _)| since == at);
            let full = self.early.len() - expired.len() >= MAX_EARLY;
            let old = now.duration_since(*at) >= EARLY_TTL || full;
            if live && !old {
                break;
            }
            if live {
                expired.push(oldest.clone());
            }
            self.early_order.pop_front();
        }
        let calls = expired.iter().map(|op| self.drop_early(op)).sum();
        // Their `start` can still come, and it must then make no capture.
        for op in &expired {
            self.given_up.insert(op);
        }
        let request = HttpRequest {
            method: String::new(),
            target: String::new(),
            headers: Vec::new(),
            body: Body::default(),
        };
        self.early.insert(op.clone(), (now, InFlight::new(request, TraceLink::default())));
        self.early_order.push_back((now, op.clone()));
        if self.early_order.len() > 4 * MAX_EARLY {
            // Ops that got their `start` leave entries behind an old one.
            let early = &self.early;
            self.early_order.retain(|(at, op)| early.get(op).is_some_and(|(since, _)| since == at));
        }
        calls
    }

    /// Forgets the early calls of `op` and returns how many they were.
    pub fn drop_early(&mut self, op: &OpId) -> u64 {
        let Some((_, early)) = self.early.remove(op) else { return 0 };
        self.bytes -= early.bytes;
        u64::try_from(early.effects.len() + early.open_calls).unwrap_or(u64::MAX)
    }

    /// An untagged call while a shim does not wait. Each op that is known, and each one whose
    /// `start` comes late, can have made it.
    pub fn untagged_call(&mut self) {
        self.calls = Calls::Untagged;
        let early = self.early.values_mut().map(|(_, flight)| flight);
        self.in_flight.values_mut().chain(early).for_each(|flight| flight.ambiguous = true);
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
