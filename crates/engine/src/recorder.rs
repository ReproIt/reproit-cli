//! Record mode: attributes calls to operations and writes a sealed capture for each failed
//! operation. Everything here fails open: bad input or a sink error costs a capture, never the
//! app's request, and memory stays bounded.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{
    Call, CallKey, Capture, CaptureId, CaptureStatus, Effect, HttpRequest, Limits, OpId, Outcome,
    Protocol, Ticks, TraceLink,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::warn::{self, Throttle};
use crate::{Dedup, EngineError, Notifier, Redactor, Store};

mod control;
mod sample;
mod seal;
mod tail;

use sample::Sampler;
use tail::{Held, Tail};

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
const QUEUE_FULL: &str = "the write queue is full, the sink is too slow";
/// Writes allowed past [`MAX_PENDING_WRITES`] that go to the local Cloud cache only. A Cloud
/// that hangs holds each upload for its timeout, and a local write ends fast, so a capture that
/// finds the uploads full still stays on this host.
const MAX_CACHE_ONLY_WRITES: usize = 192;
const UPLOADS_FULL: &str = "the Cloud upload queue is full, so it is in the local cache only";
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
    /// Ops that were open when the shim connection closed after `reproit proxy` passed a stop
    /// signal to the app. The app ended on that signal, so they are not crash captures.
    pub dropped_at_stop: u64,
    /// Failures not written because a failure of the same shape was captured within
    /// `[record] cooldown_secs`.
    pub suppressed_duplicates: u64,
    /// Requests on a `[record] ignore_paths` path. They open no op and write no capture.
    pub ignored_requests: u64,
    /// Successful requests written as `success` captures with their response: the samples under
    /// `[record] sample_success_cooldown_secs` and the tail captures that `flush_trace` wrote.
    pub sampled_success: u64,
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
    /// Ignored requests in flight. Their calls are dropped on purpose, not unattributed.
    ignored: HashSet<OpId>,
}

/// The parts that a background sink write needs after `end` has returned.
#[derive(Default)]
struct Shared {
    stats: Mutex<RecordStats>,
    pending: AtomicUsize,
    idle: Notify,
    dedup: OnceLock<Dedup>,
    throttle: Mutex<Throttle>,
    stopping: AtomicBool,
}

impl Shared {
    fn stats(&self) -> MutexGuard<'_, RecordStats> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The failure shape of `capture` when the dedup is on.
    fn shape(&self, capture: &Capture) -> Option<u64> {
        let failure = capture.kind.is_failure();
        self.dedup.get().filter(|_| failure).map(|d| d.shape(capture))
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
    sampler: OnceLock<Sampler>,
    tail: OnceLock<Tail>,
}

impl Recorder {
    #[must_use]
    pub fn new(store: Arc<Store>, redactor: Redactor, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            store,
            redactor: Arc::new(redactor),
            limits,
            state: Mutex::new(State::default()),
            shared: Arc::default(),
            notifier: OnceLock::new(),
            service: OnceLock::new(),
            ignore_paths: OnceLock::new(),
            sampler: OnceLock::new(),
            tail: OnceLock::new(),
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
        let path = crate::dedup::path_of(target);
        self.ignore_paths.get().is_some_and(|paths| paths.iter().any(|p| p == path))
    }

    /// Keeps one successful request per route in each `cooldown`, with its response
    /// (`[record] sample_success_cooldown_secs`). Zero turns it off. Only the first call counts.
    pub fn set_sample_success(&self, cooldown: Duration) {
        if !cooldown.is_zero() {
            let _ = self.sampler.set(Sampler::new(cooldown));
        }
    }

    /// Writes one capture per failure shape in each `cooldown`, so that an outage storm cannot
    /// flood the sink. Zero writes every failure. Only the first call counts.
    /// `reproit proxy` passed a stop signal to the app. From now on an op that is open when its
    /// shim connection closes is dropped, not captured as a crash: a deploy that stops the app
    /// can end it before the shim sends `end` for a request that already answered.
    pub fn stopping(&self) {
        self.shared.stopping.store(true, Ordering::Release);
    }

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

    /// A capture that never reached the sink. It counts as a sink error and prints through the
    /// same throttled warning as a failed write, so a drop is never silent.
    fn drop_unsaved(&self, capture: &Capture, why: &'static str) {
        self.shared.unwritten(self.shared.shape(capture));
        self.count(|s| s.sink_errors += 1);
        let err = EngineError::Dropped(why);
        self.shared.warn(&self.redactor, &capture.id, self.store.sink_label(), &err);
    }

    fn count(&self, add: impl FnOnce(&mut RecordStats)) {
        add(&mut self.shared.stats());
    }

    /// Polls until `busy` is false for the state, or until `limit` has passed.
    async fn wait_while(&self, limit: Duration, busy: impl Fn(&State) -> bool) {
        let deadline = tokio::time::Instant::now() + limit;
        while busy(&self.state()) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Waits at most `limit` until no op is in flight. When the app exits, its shim connection
    /// is closed, but the control server can need a moment to turn its open ops into captures.
    pub async fn settle(&self, limit: Duration) {
        self.wait_while(limit, |state| !state.in_flight.is_empty()).await;
    }

    /// Waits at most `limit` until no op in `ops` has a call without its reply. A call whose
    /// reply never comes (the server hangs, or the proxy failed open) only costs the wait.
    async fn await_replies(&self, ops: &[OpId], limit: Duration) {
        let open =
            |op: &OpId, state: &State| state.in_flight.get(op).is_some_and(|f| f.open_calls > 0);
        self.wait_while(limit, |state| ops.iter().any(|op| open(op, state))).await;
    }

    /// Builds the capture of an ended operation, or `None` when it is not kept.
    fn assemble(
        &self,
        op: OpId,
        outcome: Outcome,
        ticks: Ticks,
        status: CaptureStatus,
    ) -> Option<Capture> {
        let mut state = self.state();
        state.ignored.remove(&op);
        let flight = state.in_flight.remove(&op)?;
        state.bytes -= flight.bytes;
        drop(state);
        let failure = outcome.is_failure();
        // A success is only a sample, so it never counts as a drop.
        if flight.ambiguous || flight.too_large {
            if failure {
                let ambiguous = flight.ambiguous;
                self.count(|s| {
                    s.dropped_ambiguous += u64::from(ambiguous);
                    s.dropped_too_large += u64::from(!ambiguous);
                });
            }
            return None;
        }
        let held = Held {
            op,
            request: flight.request,
            outcome,
            effects: flight.effects,
            ticks,
            link: flight.link,
        };
        if !failure && !self.claim_sample(&held.request, &held.outcome) {
            self.hold(held);
            return None;
        }
        self.seal(held, status)
    }

    /// Redacts, seals, and writes the capture in the background.
    fn spawn_save(&self, capture: Option<Capture>) {
        let Some(mut capture) = capture else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.drop_unsaved(&capture, "no async runtime to write it");
            return;
        };
        let shared = Arc::clone(&self.shared);
        let pending = shared.pending.fetch_add(1, Ordering::AcqRel);
        if pending >= MAX_PENDING_WRITES {
            if pending < self.write_limit() {
                self.spawn_cache_only(&runtime, capture);
                return;
            }
            shared.write_done();
            self.drop_unsaved(&capture, QUEUE_FULL);
            return;
        }
        // The shape before redaction, which can change the reason.
        let shape = self.shared.shape(&capture);
        let (store, redactor) = (Arc::clone(&self.store), Arc::clone(&self.redactor));
        let notifier = self.notifier.get().cloned();
        runtime.spawn(async move {
            redactor.redact(&mut capture);
            if let Err(err) = store.save(&capture).await {
                shared.warn(&redactor, &capture.id, store.sink_label(), &err);
                shared.stats().sink_errors += 1;
                shared.unwritten(shape);
            } else {
                let mut stats = shared.stats();
                stats.captures += 1;
                stats.sampled_success += u64::from(!capture.kind.is_failure());
                drop(stats);
                // A sampled success is no failure to tell anyone about.
                if let Some(notifier) = notifier.filter(|_| capture.kind.is_failure()) {
                    notifier.notify(&capture);
                }
            }
            shared.write_done();
        });
    }
}

impl Recorder {
    /// The pending writes past which a capture is dropped. A sink with a local cache allows
    /// more, which go to that cache only.
    fn write_limit(&self) -> usize {
        if self.store.has_local_cache() {
            MAX_PENDING_WRITES + MAX_CACHE_ONLY_WRITES
        } else {
            MAX_PENDING_WRITES
        }
    }

    /// Writes the capture to the local Cloud cache with no upload. It counts as a sink error,
    /// as a failed upload does, and its slot in `pending` is already taken.
    fn spawn_cache_only(&self, runtime: &tokio::runtime::Handle, mut capture: Capture) {
        let shared = Arc::clone(&self.shared);
        let shape = shared.shape(&capture);
        let (store, redactor) = (Arc::clone(&self.store), Arc::clone(&self.redactor));
        runtime.spawn(async move {
            redactor.redact(&mut capture);
            let err = match store.save_cached(&capture).await {
                Ok(()) => EngineError::Dropped(UPLOADS_FULL),
                Err(err) => err,
            };
            shared.warn(&redactor, &capture.id, store.sink_label(), &err);
            shared.stats().sink_errors += 1;
            shared.unwritten(shape);
            shared.write_done();
        });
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
            Some(_) => Attribution::Dropped,
            None => match state.in_flight.len() {
                0 if !state.started => Attribution::Boot,
                0 => Attribution::Dropped,
                1 => {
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
        if let Attribution::Op(op) = &attribution
            && let Some(flight) = state.in_flight.get_mut(op)
        {
            flight.open_calls += 1;
        }
        drop(state);
        if attribution == Attribution::Dropped && !ignored {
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

    fn release(&self, attribution: Attribution) {
        if let Attribution::Op(op) = attribution
            && let Some(flight) = self.state().in_flight.get_mut(&op)
        {
            flight.open_calls = flight.open_calls.saturating_sub(1);
        }
    }

    fn replay(&self, _call: &Call) -> Option<Replayed> {
        None
    }
}
