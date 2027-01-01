//! The replay hub of an app process that serves many captures, one request after the other. Each
//! call goes to the replayer of the active capture, while the app and its connections stay.
//!
//! The startup calls of the app got their replies from the first capture. [`Relay::fits`] says
//! whether another capture gives the same ones, so that the app would start with it in the same
//! state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use reproit_proxy::{Attribution, Hub, Replayed, encode_msg, pg_frame, sets_tx_defaults};
use reproit_record::{
    Body, Call, Effect, EngineMsg, HttpRequest, Mode, OpId, Outcome, Protocol, Reply, Ticks,
    TraceLink,
};

use crate::{Control, QueueHub, Replayer};

/// The startup calls that the relay keeps. An app with more of them serves one capture only.
const MAX_BOOT_CALLS: usize = 4096;
/// The Postgres message with the cancel key of a connection, which is new for each connection.
const BACKEND_KEY_DATA: u8 = b'K';

/// A capture under replay: the hub of its calls and the hub of its queue stand-ins.
pub type Serving = (Arc<Replayer>, Arc<QueueHub>);

struct BootCall {
    call: Call,
    setup: bool,
    reply: Option<Replayed>,
}

struct Targets {
    active: Serving,
    /// Work that the app does after its answer can still send calls for the capture before.
    previous: Option<Arc<Replayer>>,
}

pub struct Relay {
    targets: RwLock<Targets>,
    /// `None` after more than `MAX_BOOT_CALLS`.
    boot: Mutex<Option<Vec<BootCall>>>,
    /// A connection changed its default transaction modes, and later captures can get it.
    other_tx_defaults: AtomicBool,
}

impl Relay {
    /// The app starts with the replies of `first`.
    #[must_use]
    pub fn new(first: Serving) -> Arc<Self> {
        let targets = Targets { active: first, previous: None };
        Arc::new(Self {
            targets: RwLock::new(targets),
            boot: Mutex::new(Some(Vec::new())),
            other_tx_defaults: AtomicBool::new(false),
        })
    }

    /// Makes `next` the capture that gets the calls. Only between two requests.
    pub fn activate(&self, next: Serving) {
        self.pass_tx_defaults(&next.0);
        let mut targets = self.targets.write().unwrap_or_else(PoisonError::into_inner);
        let before = std::mem::replace(&mut targets.active, next);
        targets.previous = Some(before.0);
    }

    /// True when `op` names a capture that the relay still serves, so that its frames and calls
    /// would be taken for those of another one.
    #[must_use]
    pub fn knows(&self, op: &OpId) -> bool {
        let targets = self.targets.read().unwrap_or_else(PoisonError::into_inner);
        targets.active.0.op_id() == op || targets.previous.as_ref().is_some_and(|p| p.op_id() == op)
    }

    /// True when `next` answers each startup call of the app as the first capture did. It uses up
    /// the startup calls of `next`, as the start of an app does.
    #[must_use]
    pub fn fits(&self, next: &Replayer) -> bool {
        self.pass_tx_defaults(next);
        let boot = self.boot.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(calls) = boot.as_ref() else { return false };
        let same = |made: &BootCall| {
            same_reply(ask(next, &made.call, made.setup).as_ref(), made.reply.as_ref())
        };
        calls.iter().all(same) && next.divergence().is_none()
    }

    fn pass_tx_defaults(&self, next: &Replayer) {
        if self.other_tx_defaults.load(Ordering::SeqCst) {
            next.tx_defaults_changed();
        }
    }

    fn active(&self) -> Arc<Replayer> {
        Arc::clone(&self.targets.read().unwrap_or_else(PoisonError::into_inner).active.0)
    }

    /// The replayer of the capture `op`, and whether the app still starts.
    fn of(&self, op: Option<&OpId>) -> Option<(Arc<Replayer>, bool)> {
        let targets = self.targets.read().unwrap_or_else(PoisonError::into_inner);
        let active = &targets.active.0;
        if op.is_none_or(|op| op == active.op_id()) {
            return Some((Arc::clone(active), targets.previous.is_none() && !active.started()));
        }
        let previous = targets.previous.as_ref().filter(|p| Some(p.op_id()) == op)?;
        Some((Arc::clone(previous), false))
    }

    /// A call with the tag of a capture that is not active never uses a reply of the active one.
    fn answer(&self, tag: Option<&OpId>, call: &Call, setup: bool) -> Option<Replayed> {
        if sets_tx_defaults(call) {
            self.tx_defaults_changed();
        }
        let (replayer, booting) = self.of(tag)?;
        let reply = ask(&replayer, call, setup);
        if booting {
            let mut boot = self.boot.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(calls) = boot.as_mut().filter(|calls| calls.len() < MAX_BOOT_CALLS) {
                calls.push(BootCall { call: call.clone(), setup, reply: reply.clone() });
            } else {
                *boot = None;
            }
        }
        reply
    }
}

fn ask(replayer: &Replayer, call: &Call, setup: bool) -> Option<Replayed> {
    if setup { replayer.replay_setup(call) } else { replayer.replay(call) }
}

/// True for two replies that an app cannot tell apart, but for the cancel key of a connection.
fn same_reply(a: Option<&Replayed>, b: Option<&Replayed>) -> bool {
    a == b
        || match (a, b) {
            (
                Some(Replayed::Recorded(Reply::Postgres { wire: a })),
                Some(Replayed::Recorded(Reply::Postgres { wire: b })),
            ) => without_key(a).is_some_and(|a| Some(a) == without_key(b)),
            _ => false,
        }
}

fn without_key(wire: &Body) -> Option<Vec<u8>> {
    let (bytes, mut at, mut out) = (wire.to_bytes().ok()?, 0, Vec::new());
    while at < bytes.len() {
        let (frame, used) = pg_frame(&bytes[at..]).ok()??;
        if frame.tag != BACKEND_KEY_DATA {
            out.extend(encode_msg(frame.tag, &frame.body));
        }
        at += used;
    }
    Some(out)
}

impl Hub for Relay {
    fn attribute(&self, _protocol: Protocol, _tag: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }

    fn record(&self, _attribution: Attribution, _effect: Effect, _support: bool) {}

    fn replay(&self, call: &Call) -> Option<Replayed> {
        self.answer(None, call, false)
    }

    fn replay_tagged(&self, tag: Option<&OpId>, call: &Call) -> Option<Replayed> {
        self.answer(tag, call, false)
    }

    fn replay_setup(&self, call: &Call) -> Option<Replayed> {
        self.answer(None, call, true)
    }

    fn tx_defaults_changed(&self) {
        self.other_tx_defaults.store(true, Ordering::SeqCst);
        self.active().tx_defaults_changed();
    }

    fn many_connections(&self) -> bool {
        true
    }
}

impl Control for Relay {
    fn mode(&self) -> Mode {
        Mode::Replay
    }

    fn start(&self, op: OpId, req: HttpRequest, link: TraceLink) -> EngineMsg {
        self.active().start(op, req, link)
    }

    fn end(&self, op: OpId, outcome: Outcome, ticks: Ticks) -> EngineMsg {
        match self.of(Some(&op)) {
            Some((replayer, _)) => replayer.end(op, outcome, ticks),
            None => EngineMsg::OK,
        }
    }

    fn many_connections(&self) -> bool {
        true
    }
}

/// The hub of the queue stand-ins of a [`Relay`].
pub struct RelayQueue(pub Arc<Relay>);

impl RelayQueue {
    fn active(&self) -> Arc<QueueHub> {
        let targets = self.0.targets.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&targets.active.1)
    }
}

impl Hub for RelayQueue {
    fn attribute(&self, _protocol: Protocol, _tag: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }

    fn record(&self, _attribution: Attribution, _effect: Effect, _support: bool) {}

    fn replay(&self, call: &Call) -> Option<Replayed> {
        self.active().replay(call)
    }

    fn queue_read(&self, command: &str) {
        self.active().queue_read(command);
    }

    fn many_connections(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use reproit_proxy::{Hub, encode_msg};
    use reproit_record::{Body, Call, Capture, Effect, PgStep, Reply};
    use serde_json::json;

    use super::{Relay, Serving};
    use crate::{QueueHub, Replayer, matcher::is_connection_check};

    fn effect(sql: &str, reply: &[(u8, &[u8])]) -> Effect {
        let step =
            PgStep { sql: sql.into(), params: vec![], execute: true, messages: String::new() };
        let wire: Vec<u8> = reply.iter().flat_map(|(tag, body)| encode_msg(*tag, body)).collect();
        let reply = Reply::Postgres { wire: Body::from_bytes(&wire) };
        Effect::new(Call::Postgres { steps: vec![step] }, reply)
    }

    fn serving(op: &str, support: Vec<Effect>, effects: Vec<Effect>) -> Serving {
        let request = json!({"method": "GET", "target": "/", "headers": [], "body": {"text": ""}});
        let mut capture: Capture = serde_json::from_value(json!({
            "format": reproit_record::FORMAT, "id": reproit_record::CaptureId::new(1, 1), "recorded_at_ms": 1, "op_id": op,
            "request": request, "outcome": {"status": 200, "error": null}, "effects": [],
            "boot": [], "support": [], "ticks": reproit_record::Ticks::default()}))
        .unwrap();
        (capture.support, capture.effects) = (support, effects);
        let replayer = Replayer::new(capture, BTreeMap::new());
        let queue = QueueHub::new(Arc::clone(&replayer));
        (replayer, queue)
    }

    #[test]
    fn captures_fit_when_only_the_cancel_key_differs() {
        let hello = |key: &[u8], version: &[u8]| {
            vec![effect("SHOW x", &[(b'S', version), (b'K', key), (b'Z', b"I")])]
        };
        let relay = Relay::new(serving("a", hello(b"1", b"v17"), vec![]));
        let call = hello(b"1", b"v17").remove(0).call;
        assert!(relay.replay(&call).is_some(), "the app starts");
        assert!(relay.fits(&serving("b", hello(b"2", b"v17"), vec![]).0));
        assert!(!relay.fits(&serving("c", hello(b"1", b"v16"), vec![]).0));
        assert!(!relay.fits(&serving("d", vec![], vec![]).0));
    }

    #[test]
    fn a_late_call_of_the_capture_before_uses_no_reply_of_the_active_one() {
        let read = || vec![effect("SELECT a", &[(b'D', b"1")])];
        let relay = Relay::new(serving("a", vec![], vec![]));
        let next = serving("b", vec![], read());
        relay.activate((Arc::clone(&next.0), Arc::clone(&next.1)));
        let (a, b, other) = ("a".to_owned(), "b".to_owned(), "c".to_owned());
        let [a, b, other] = [a, b, other].map(|op| op.try_into().unwrap());
        assert!(relay.knows(&a) && relay.knows(&b) && !relay.knows(&other));
        let _ = relay.replay_tagged(Some(&a), &read()[0].call);
        assert_eq!(relay.replay_tagged(Some(&other), &read()[0].call), None);
        assert!(!next.0.is_complete());
    }

    #[test]
    fn only_a_round_trip_without_information_is_a_connection_check() {
        let done: &[(u8, &[u8])] = &[(b'C', b"BEGIN\0"), (b'Z', b"T")];
        for sql in ["BEGIN;", ";", " begin ", "SELECT 1"] {
            assert!(is_connection_check(&effect(sql, done)), "{sql}");
        }
        for sql in ["COMMIT", "SELECT 1 FROM t", "BEGIN; DELETE FROM t", "SELECT 10"] {
            assert!(!is_connection_check(&effect(sql, done)), "{sql}");
        }
        assert!(!is_connection_check(&effect("BEGIN", &[(b'E', b"no"), (b'Z', b"I")])));
        assert!(!is_connection_check(&effect("BEGIN", &[])), "the connection was lost");
    }
}
