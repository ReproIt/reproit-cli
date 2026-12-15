//! Record mode: attributes calls to operations and writes a sealed capture for each failed
//! operation. Everything here fails open: bad input or a sink error costs a capture, never the
//! app's request, and memory stays bounded.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{
    Body, Call, CallKey, Capture, CaptureId, CaptureStatus, Effect, EngineMsg, FORMAT, HttpRequest,
    Limits, Mode, OpId, Outcome, Protocol, RecordError, Ticks, TraceLink,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::warn::{self, Throttle};
use crate::{Closing, Control, Dedup, EngineError, Notifier, Redactor, Store};

const MAX_IN_FLIGHT: usize = 10_000;
/// Body bytes that all ops in flight may hold together, in largest bodies: 512 MiB with the
/// default limits. An outage piles up ops that wait on a hung dependency, and a count bound
/// alone would let them hold gigabytes. An op past this budget is dropped as too large, and its
/// effects are freed at once.
const IN_FLIGHT_BODIES: usize = 128;
const MAX_SUPPORT: usize = 1_000;
const MAX_BOOT: usize = 500;
/// Captures waiting for the sink. Beyond this a capture is dropped and counted as a sink error,
/// so a slow sink cannot hold unbounded memory.
const MAX_PENDING_WRITES: usize = 64;
/// How often [`Recorder::settle`] looks at the ops in flight.
const SETTLE_POLL: Duration = Duration::from_millis(10);
/// How long a crash capture waits for replies to calls that were on the wire when the app
/// ended. The proxy still reads such a reply from the server and records it, so a short wait
/// puts the last call of a crashed request in its capture. It is shorter than the settle time
/// that `reproit proxy` gives at exit.
const CRASH_REPLY_WAIT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordStats {
    pub captures: u64,
    pub dropped_ambiguous: u64,
    pub dropped_unattributed: u64,
    pub dropped_too_large: u64,
    pub sink_errors: u64,
    /// Files deleted from the sink folder or Cloud cache to keep it under `[store] max_bytes`.
    pub evicted: u64,
    pub ops_started: u64,
    /// Ops that were open when their shim connection closed. Each one becomes a
    /// `process_crashed` capture unless it is ambiguous or too large.
    pub crashed: u64,
    /// Failures not written because a failure of the same shape was captured within
    /// `[record] cooldown_secs`.
    pub suppressed_duplicates: u64,
    /// Requests on a `[record] ignore_paths` path. They open no op and write no capture.
    pub ignored_requests: u64,
    /// Untagged calls that made 2 or more operations ambiguous, so the warning can name them.
    pub ambiguous_by_protocol: BTreeMap<Protocol, u64>,
}

struct InFlight {
    request: HttpRequest,
    link: TraceLink,
    effects: Vec<Effect>,
    /// Calls attributed to the op whose reply is not recorded yet.
    open_calls: usize,
    ambiguous: bool,
    too_large: bool,
    /// Body bytes of the request and the effects, counted in `State::bytes`.
    bytes: usize,
}

impl InFlight {
    /// Drops the effects of an op that can no longer become a capture and frees their bytes.
    fn give_up(&mut self, total: &mut usize) {
        self.too_large = true;
        self.effects = Vec::new();
        *total -= self.bytes;
        self.bytes = 0;
    }
}

#[derive(Default)]
struct State {
    in_flight: HashMap<OpId, InFlight>,
    /// The sum of `InFlight::bytes`, at most [`Recorder::budget`].
    bytes: usize,
    started: bool,
    boot: Vec<Effect>,
    support: BTreeMap<CallKey, Effect>,
}

/// The parts that a background sink write needs after `end` has returned.
struct Shared {
    stats: Mutex<RecordStats>,
    pending: AtomicUsize,
    idle: Notify,
    dedup: OnceLock<Dedup>,
    throttle: Mutex<Throttle>,
}

impl Shared {
    fn stats(&self) -> MutexGuard<'_, RecordStats> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The failure shape of `capture` when the dedup is on.
    fn shape(&self, capture: &Capture) -> Option<u64> {
        self.dedup.get().map(|d| d.shape(capture))
    }

    /// Ends the cooldown of a capture that was admitted but not written.
    fn unwritten(&self, shape: Option<u64>) {
        if let (Some(dedup), Some(shape)) = (self.dedup.get(), shape) {
            dedup.forget(shape);
        }
    }

    /// Prints the failure to stderr unless another warning for this sink printed a moment ago.
    fn warn(&self, redactor: &Redactor, id: &CaptureId, sink: &str, err: &EngineError) {
        let now = Instant::now();
        let due = self.throttle.lock().unwrap_or_else(PoisonError::into_inner).check(now);
        if let Some(suppressed) = due {
            eprintln!("{}", warn::line(redactor, &id.to_string(), sink, err, suppressed));
        }
    }

    fn write_done(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }
}

pub struct Recorder {
    store: Arc<Store>,
    pub(crate) redactor: Arc<Redactor>,
    limits: Limits,
    state: Mutex<State>,
    shared: Arc<Shared>,
    notifier: OnceLock<Arc<Notifier>>,
    service: OnceLock<String>,
    ignore_paths: OnceLock<Vec<String>>,
}

impl Recorder {
    #[must_use]
    pub fn new(store: Arc<Store>, redactor: Redactor, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            store,
            redactor: Arc::new(redactor),
            limits,
            state: Mutex::new(State::default()),
            shared: Arc::new(Shared {
                stats: Mutex::new(RecordStats::default()),
                pending: AtomicUsize::new(0),
                idle: Notify::new(),
                dedup: OnceLock::new(),
                throttle: Mutex::new(Throttle::default()),
            }),
            notifier: OnceLock::new(),
            service: OnceLock::new(),
            ignore_paths: OnceLock::new(),
        })
    }

    /// Names the service in every capture, so that `reproit trace` can show it.
    pub fn set_service(&self, name: String) {
        let _ = self.service.set(name);
    }

    /// Sets the paths (`[record] ignore_paths`) whose requests open no op. Only the first call
    /// counts. Without a call, every request opens an op.
    pub fn set_ignore_paths(&self, paths: Vec<String>) {
        let _ = self.ignore_paths.set(paths);
    }

    fn ignores(&self, target: &str) -> bool {
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        self.ignore_paths.get().is_some_and(|paths| paths.iter().any(|p| p == path))
    }

    /// Writes one capture per failure shape in each `cooldown`, so that an outage storm cannot
    /// flood the sink. Zero writes every failure. Only the first call counts.
    pub fn set_cooldown(&self, cooldown: Duration) {
        let _ = self.shared.dedup.set(Dedup::new(cooldown));
    }

    /// Sends a notice after each successful capture write. Only the first call counts.
    pub(crate) fn set_notifier(&self, notifier: Arc<Notifier>) {
        let _ = self.notifier.set(notifier);
    }

    /// The body bytes that all ops in flight may hold together.
    fn budget(&self) -> usize {
        self.limits.max_body_bytes.saturating_mul(IN_FLIGHT_BODIES)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic elsewhere must not stop recording or block the app.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn stats(&self) -> RecordStats {
        self.shared.stats().clone()
    }

    /// Captures handed to the sink and not yet written or failed.
    #[must_use]
    pub fn pending_writes(&self) -> usize {
        self.shared.pending.load(Ordering::Acquire)
    }

    /// Waits until every capture handed to the sink has been written or has failed.
    pub async fn flush(&self) {
        loop {
            let idle = self.shared.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.shared.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    fn count(&self, add: impl FnOnce(&mut RecordStats)) {
        add(&mut self.shared.stats());
    }

    /// Waits at most `limit` until no op is in flight. When the app exits, its shim connection
    /// is closed, but the control server can need a moment to turn its open ops into captures.
    pub async fn settle(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while !self.state().in_flight.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Waits at most `limit` until no op in `ops` has a call without its reply. A call whose
    /// reply never comes (the server hangs, or the proxy failed open) only costs the wait.
    async fn await_replies(&self, ops: &[OpId], limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            let waiting = {
                let state = self.state();
                ops.iter().any(|op| state.in_flight.get(op).is_some_and(|f| f.open_calls > 0))
            };
            if !waiting {
                return;
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Builds the capture of an ended operation, or `None` when it is not kept.
    fn assemble(
        &self,
        op: OpId,
        outcome: Outcome,
        ticks: Ticks,
        status: CaptureStatus,
    ) -> Option<Capture> {
        let flight = {
            let mut state = self.state();
            let flight = state.in_flight.remove(&op)?;
            state.bytes -= flight.bytes;
            flight
        };
        if !outcome.is_failure() {
            return None;
        }
        if flight.ambiguous {
            self.count(|s| s.dropped_ambiguous += 1);
            return None;
        }
        if flight.too_large {
            self.count(|s| s.dropped_too_large += 1);
            return None;
        }
        let now = crate::now_ms();
        let mut random = [0u8; 4];
        crate::os_random(&mut random);
        let mut capture = Capture {
            format: FORMAT,
            id: CaptureId::new(now, u32::from_le_bytes(random)),
            recorded_at_ms: now,
            op_id: op,
            status,
            request: flight.request,
            outcome,
            effects: flight.effects,
            boot: Vec::new(),
            support: Vec::new(),
            ticks,
            trace_id: flight.link.trace,
            parent_op_id: flight.link.parent,
            service: self.service.get().cloned(),
            origin: reproit_record::Origin::Recorded,
            kind: reproit_record::Kind::Failure,
            answers: BTreeMap::new(),
            name: None,
        };
        // The dedup looks before boot and support are copied, so a storm copies nothing.
        if self.shared.dedup.get().is_some_and(|d| !d.admit(&capture, Instant::now())) {
            self.count(|s| s.suppressed_duplicates += 1);
            return None;
        }
        // A sink that is behind would drop the capture anyway, so do not copy boot and support.
        if self.shared.pending.load(Ordering::Acquire) >= MAX_PENDING_WRITES {
            self.shared.unwritten(self.shared.shape(&capture));
            self.count(|s| s.sink_errors += 1);
            return None;
        }
        {
            let state = self.state();
            capture.boot.clone_from(&state.boot);
            capture.support = state.support.values().cloned().collect();
        }
        match capture.validate(self.limits) {
            Ok(()) => return Some(capture),
            Err(RecordError::TooLarge { .. }) => self.count(|s| s.dropped_too_large += 1),
            // The shim sent a request or ticks that no capture may hold.
            Err(_) => self.count(|s| s.sink_errors += 1),
        }
        self.shared.unwritten(self.shared.shape(&capture));
        None
    }

    /// Redacts, seals, and writes the capture in the background.
    fn spawn_save(&self, mut capture: Capture) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.count(|s| s.sink_errors += 1);
            return;
        };
        let shared = Arc::clone(&self.shared);
        // The shape before redaction, which can change the reason.
        let shape = shared.shape(&capture);
        let pending = shared.pending.fetch_add(1, Ordering::AcqRel);
        if pending >= MAX_PENDING_WRITES {
            shared.unwritten(shape);
            shared.write_done();
            self.count(|s| s.sink_errors += 1);
            return;
        }
        let (store, redactor) = (Arc::clone(&self.store), Arc::clone(&self.redactor));
        let notifier = self.notifier.get().cloned();
        runtime.spawn(async move {
            redactor.redact(&mut capture);
            let saved = store.save(&capture).await;
            if let Err(err) = &saved {
                shared.warn(&redactor, &capture.id, store.sink_label(), err);
            }
            if saved.is_ok() {
                shared.stats().captures += 1;
                if let Some(notifier) = notifier {
                    notifier.notify(&capture);
                }
            } else {
                shared.stats().sink_errors += 1;
                shared.unwritten(shape);
            }
            shared.write_done();
        });
    }
}

impl Hub for Recorder {
    fn attribute(&self, protocol: Protocol, tag: Option<&OpId>) -> Attribution {
        let mut state = self.state();
        let attribution = match tag {
            Some(op) if state.in_flight.contains_key(op) => Attribution::Op(op.clone()),
            Some(_) => Attribution::Dropped,
            None => match state.in_flight.len() {
                0 if !state.started => Attribution::Boot,
                0 => Attribution::Dropped,
                1 => {
                    let op = state.in_flight.keys().next().cloned();
                    op.map_or(Attribution::Dropped, Attribution::Op)
                }
                _ => {
                    for flight in state.in_flight.values_mut() {
                        flight.ambiguous = true;
                    }
                    self.count(|s| *s.ambiguous_by_protocol.entry(protocol).or_default() += 1);
                    return Attribution::Dropped;
                }
            },
        };
        if let Attribution::Op(op) = &attribution
            && let Some(flight) = state.in_flight.get_mut(op)
        {
            flight.open_calls += 1;
        }
        drop(state);
        if attribution == Attribution::Dropped {
            self.count(|s| s.dropped_unattributed += 1);
        }
        attribution
    }

    fn record(&self, attribution: Attribution, effect: Effect, support: bool) {
        let mut state = self.state();
        if support {
            let full = state.support.len() >= MAX_SUPPORT;
            if !full || state.support.contains_key(&effect.key) {
                state.support.insert(effect.key.clone(), effect);
            }
            return;
        }
        match attribution {
            Attribution::Op(op) => {
                let State { in_flight, bytes, .. } = &mut *state;
                if let Some(flight) = in_flight.get_mut(&op) {
                    flight.open_calls = flight.open_calls.saturating_sub(1);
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

    fn replay(&self, _call: &Call) -> Option<Replayed> {
        None
    }
}

impl Control for Recorder {
    fn mode(&self) -> Mode {
        Mode::Record
    }

    fn start(&self, op: OpId, mut req: HttpRequest, link: TraceLink) -> EngineMsg {
        // The request still runs. With no op in flight it can neither be ambiguous nor
        // make another op ambiguous, and its `end` finds no op and writes nothing.
        if self.ignores(&req.target) {
            self.count(|s| s.ignored_requests += 1);
            return EngineMsg::Ok;
        }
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
                    bytes,
                };
                state.in_flight.insert(op, flight);
            }
        }
        self.count(|s| s.ops_started += 1);
        EngineMsg::Ok
    }

    fn end(&self, op: OpId, outcome: Outcome, ticks: Ticks) -> EngineMsg {
        if let Some(capture) = self.assemble(op, outcome, ticks, CaptureStatus::Failed) {
            self.spawn_save(capture);
        }
        EngineMsg::Ok
    }

    /// Each op still in flight becomes a capture from the calls the proxies gave it, after a
    /// bounded wait for replies still on the wire. The shim sends ticks only with `end`, so the
    /// capture has none and replay uses the real sources.
    fn closed(&self, open: Vec<OpId>) -> Closing<'_> {
        // Count as a pending write while ops leave `in_flight`, so that `flush` after `settle`
        // also waits for the captures made here.
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            self.await_replies(&open, CRASH_REPLY_WAIT).await;
            for op in open {
                if !self.state().in_flight.contains_key(&op) {
                    continue;
                }
                self.count(|s| s.crashed += 1);
                let outcome = Outcome::process_crashed();
                let status = CaptureStatus::ProcessCrashed;
                if let Some(capture) = self.assemble(op, outcome, Ticks::default(), status) {
                    self.spawn_save(capture);
                }
            }
            self.shared.write_done();
        })
    }
}
