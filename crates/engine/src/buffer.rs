//! The record-mode buffer: open operations collect their effects, and each finished one
//! enters a bounded ring. A failure or a sampled success becomes a capture of the startup,
//! the ring (the prefix), and the operation. It runs in hooked code, so it never blocks
//! for long or fails the app: a problem drops the capture and counts it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use reproit_record::config::{self, CaptureRules, Config, SampleRate};
use reproit_record::encode::to_canonical;
use reproit_record::limits::{
    BODY_BYTES, CAPTURE_WAIT, CHILD_OPERATIONS, EFFECTS_PER_OPERATION, EXPIRED_CAPTURES,
    FRAME_BYTES, PREFIX_BYTES, PREFIX_OPERATIONS, RETENTION_DAYS,
};
use reproit_record::outcome::{CANCELLED, CANCELLED_STATUS};
use reproit_record::{
    Body, Call, Capture, CaptureId, Effect, EffectKind, ErrorIdentity, Input, Label, Operation,
    OperationId, OperationKind, Outcome, Replayability, Revision, encode_capture,
};
use serde_json::Value;

use crate::journal::seal::JournalKey;
use crate::journal::{self, CrashReporter, Journal, Meta, Open, Record as JournalRecord};
use crate::memory::Cgroup;
use crate::redact::{self, Redactor};
use crate::sample::{Captured, Sampler, Sampling, path_digest};
use crate::sink::seal::{PRIVATE_KEY, PUBLIC_KEY, Seal};
use crate::sink::{SPOOL_RETRY, Store, Uploader};

/// A fault the SDK fault tests inject through `REPROIT_FAULT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fault {
    Begin,
    Effect,
    End,
    Sink,
}

pub struct RecordSettings {
    pub revision: Revision,
    pub runtime: String,
    pub sdk_version: String,
    pub fault: Option<Fault>,
}

pub struct Recorder {
    settings: RecordSettings,
    redactor: Redactor,
    pub(crate) sampler: Mutex<Sampler>,
    pub(crate) sampling: Sampling,
    pub(crate) state: Mutex<State>,
    uploader: Uploader,
    pub(crate) journal: OnceLock<Journal>,
    /// Where and how `open_journal` creates the journal, and its key.
    pub(crate) journal_spec: Option<(PathBuf, Meta, usize, JournalKey)>,
    captures: AtomicU64,
    dropped: AtomicU64,
    next_capture: AtomicU64,
    /// A fatal error was journaled: the journal must stay for its reader.
    fatal_seen: AtomicBool,
    /// A thread ends a capture's wait by time (`watch_captures`).
    waits: AtomicBool,
    /// Calls that started and have no result yet (decision 246).
    pub(crate) in_flight: Mutex<HashMap<u64, crate::in_flight::Started>>,
    pub(crate) next_call: AtomicU64,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) open: HashMap<OperationId, Open>,
    startup: Option<Operation>,
    ring: Ring,
    pending: Vec<Pending>,
}

/// Finished operations within the prefix limits. The journal reader uses it too.
#[derive(Clone, Default)]
pub(crate) struct Ring {
    pub(crate) ops: VecDeque<(Operation, usize)>,
    bytes: usize,
}

/// A capture whose target ended while other operations were open. Each one
/// joins its prefix when it ends, until the deadline.
struct Pending {
    startup: Operation,
    ring: Ring,
    target: Operation,
    incomplete: Option<String>,
    waiting: HashSet<OperationId>,
    deadline: Instant,
}

/// The embedded revision, else `REPROIT_REVISION`. Without a valid one,
/// record mode stays off and the app runs.
fn record_revision(embedded: &str) -> Result<Revision, String> {
    let revision = match embedded {
        "" => std::env::var("REPROIT_REVISION").unwrap_or_default(),
        embedded => embedded.to_owned(),
    };
    let hint = "Set REPROIT_REVISION to the git commit SHA when you build or start the app";
    Revision::try_from(revision).map_err(|error| format!("{error}. {hint}"))
}

/// The monotonic clock of `Span`, so a wall clock change cannot reorder operations.
pub fn elapsed_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

impl Recorder {
    /// The SDK recorder: `reproit.toml` from `REPROIT_CONFIG` or the working directory,
    /// and `REPROIT_FAULT`. It reports the crashes of ended processes, then starts its journal.
    pub fn from_environment(revision: &str, runtime: &str, sdk: &str) -> Result<Self, String> {
        // First, so a record mode that stays off prints only its reason.
        let recorder = Recorder::configured(revision, runtime, sdk)?;
        // Without a seal key record mode runs and captures nothing, which a
        // required capture refuses (decision 256).
        if recorder.uploader.seal().is_none() && capture_required() {
            return Err(format!("{PUBLIC_KEY} is not set in reproit.toml"));
        }
        if std::env::var_os(PRIVATE_KEY).is_some_and(|key| !key.is_empty()) {
            eprintln!(
                "reproit: {PRIVATE_KEY} is set, but the app must not hold it: it opens every \
                 capture. Remove it from the app environment, and keep it only where you run \
                 `reproit fix`. Recording continues."
            );
        }
        let (key, warning) = JournalKey::from_environment();
        warning.inspect(|warning| eprintln!("{warning}"));
        let key = key.map_err(|error| eprintln!("reproit: no crash journal: {error}"));
        let reporter = CrashReporter::new(journal::dir(), recorder, key.clone().ok());
        if reporter.recorder.uploader.seal().is_none() {
            eprintln!("reproit: {PUBLIC_KEY} is not set: captures are not uploaded or written");
        }
        let ended = reporter.report_ended();
        if ended.journals > 0 {
            let summary = ended.summary();
            eprintln!("reproit: an earlier process ended without a clean exit: {summary}");
        }
        let (dir, mut recorder) = (reporter.dir, reporter.recorder);
        recorder.uploader.check_sink();
        let meta = Meta {
            revision: recorder.settings.revision.as_str().to_owned(),
            runtime: runtime.to_owned(),
            sdk_version: sdk.to_owned(),
            pid: std::process::id(),
            // The wall clock of the span clock origin, so the reader can
            // put the last alive time on the span clock (decision 328).
            started_at_ms: now_ms().saturating_sub(elapsed_us() / 1000),
            memory_limit_bytes: Cgroup::of_self().and_then(|cgroup| cgroup.limit_bytes()),
            os: reproit_record::Os::HOST,
        };
        let bytes = journal::size_for(meta.memory_limit_bytes, capture_rules().journal_mib);
        recorder.journal_spec = key.ok().map(|key| (dir, meta, bytes, key));
        recorder.open_journal(None);
        Ok(recorder)
    }

    pub(crate) fn configured(revision: &str, runtime: &str, sdk: &str) -> Result<Self, String> {
        let (revision, config_path) = (record_revision(revision)?, config_path());
        let mask_key = crate::redact::record_key()?;
        let loaded = config_path.exists().then(|| Config::load(&config_path));
        let config = loaded.transpose().map_err(|error| error.to_string())?;
        let parent = config_path.parent().filter(|p| !p.as_os_str().is_empty());
        let root = parent.unwrap_or(Path::new("."));
        let sink = config.as_ref().and_then(|c| c.sink.as_ref());
        let store = Store::open(sink, root).map_err(|error| error.to_string())?;
        // On its own thread, so a large `dir` sink never slows the start.
        if let Ok(store) = Store::open(sink, root) {
            let days = sink.map_or(RETENTION_DAYS, config::Sink::retention_days);
            let cutoff_ms = now_ms().saturating_sub(u64::from(days) * 86_400_000);
            let expire = move || store.delete_expired(cutoff_ms, EXPIRED_CAPTURES);
            let thread = std::thread::Builder::new().name("reproit-retention".into());
            let _ = thread.spawn(expire);
        }
        let public_key = sink.and_then(|sink| sink.public_key.as_deref());
        let seal = (public_key.map(Seal::parse).transpose()).map_err(|error| error.to_string())?;
        let fault = std::env::var("REPROIT_FAULT").ok().map(Value::String);
        let fault: Option<Fault> = fault.and_then(|name| serde_json::from_value(name).ok());
        let sample = config.as_ref().map_or(SampleRate::ALL, |c| c.record.sample);
        let redactor =
            Redactor::with_key(config.map(|c| c.redact).unwrap_or_default(), Some(mask_key));
        let settings = RecordSettings {
            revision,
            runtime: runtime.to_owned(),
            sdk_version: sdk.to_owned(),
            fault,
        };
        let (spool, fault_sink) = (journal::dir().join("spool"), fault == Some(Fault::Sink));
        let uploader = Uploader::start(store, spool, SPOOL_RETRY, fault_sink, seal);
        let mut recorder = Recorder::new(settings, redactor, uploader);
        recorder.sampling = Sampling::new(sample);
        Ok(recorder)
    }

    pub fn new(settings: RecordSettings, redactor: Redactor, uploader: Uploader) -> Recorder {
        Recorder {
            settings,
            redactor,
            sampler: Mutex::new(Sampler::default()),
            sampling: Sampling::new(SampleRate::ALL),
            state: Mutex::new(State::default()),
            uploader,
            journal: OnceLock::new(),
            journal_spec: None,
            captures: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            next_capture: AtomicU64::new(0),
            fatal_seen: AtomicBool::new(false),
            waits: AtomicBool::new(false),
            in_flight: Mutex::default(),
            next_call: AtomicU64::new(0),
        }
    }

    pub fn journal(&self) -> Option<&Journal> {
        self.journal.get()
    }

    /// Whether the startup operation runs, and the finished one.
    pub(crate) fn startup(&self) -> (bool, Option<Operation>) {
        let Ok(state) = self.state.lock() else {
            return (true, None);
        };
        let running = state.open.contains_key(&OperationId::startup());
        (running, state.startup.clone())
    }

    /// The record is made only when there is a journal.
    pub(crate) fn journal_write(&self, record: impl FnOnce() -> JournalRecord) {
        if self.journal().is_some()
            && let Ok(json) = serde_json::to_vec(&record())
        {
            self.journal_json(&json, false);
        }
    }

    /// Writes one journal record after redaction. The Node.js SDK sends the
    /// records that it must not write itself here.
    pub fn journal_json(&self, json: &[u8], force: bool) {
        let write = |journal: &&Journal| self.write_redacted(journal, json, force);
        self.journal().inspect(write);
    }

    /// Redaction parses the record only on a scan hit or with `force`.
    pub(crate) fn write_redacted(&self, journal: &Journal, json: &[u8], force: bool) {
        if let Some(redacted) = self.redactor.journal(json, force) {
            journal.write_record(&redacted, &self.redactor.journal_subjects(&redacted));
        }
    }

    /// An effect record, redacted. An environment value or a secret crypto
    /// output (a signed token, a password hash) is a secret that no scan knows
    /// yet. Verified claims are app data: the scan finds their rule names.
    pub(crate) fn redacted_effect<'a>(&self, json: &'a str, call: &Call) -> Option<Cow<'a, [u8]>> {
        use EffectKind::{Clock, Random, Spawn, Timer};
        let force = matches!(call, Call::Env { .. }) || redact::secret_output(call);
        match call.kind() {
            // No text that a rule masks, and capture redaction never changes them.
            Clock | Random | Timer | Spawn => Some(Cow::Borrowed(json.as_bytes())),
            _ => self.redactor.journal(json.as_bytes(), force),
        }
    }

    /// Writes an effect or pending record, redacted as `redacted_effect` does.
    pub(crate) fn write_effect(&self, journal: &Journal, json: Option<&str>, call: &Call) {
        if let Some(json) = json.and_then(|j| self.redacted_effect(j, call)) {
            journal.write_record(&json, &self.redactor.journal_subjects(&json));
        }
    }

    /// The redactor of this process, for the Node.js SDK's journal scan.
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// A panic that may abort, or an uncaught exception.
    pub fn fatal(&self, operation: Option<&OperationId>, error: &ErrorIdentity) {
        self.fatal_seen.store(true, Ordering::Relaxed);
        let (id, error) = (operation.cloned(), error.clone());
        self.journal_write(|| JournalRecord::Fatal { id, error });
    }

    pub fn mark_clean(&self) {
        self.journal().inspect(|journal| journal.mark_clean());
    }

    /// Marks the journal clean, and deletes it when no operation is open, no fatal error
    /// was seen, the spool is empty, and `keep` is false (the Node.js SDK tracks operations).
    pub fn finish_clean(&self, keep: bool) {
        self.mark_clean();
        let open = self.state.lock().map_or(true, |s| !s.open.is_empty());
        let keep = keep || open || self.fatal_seen.load(Ordering::Relaxed);
        if let Some(journal) = self.journal()
            && !keep
            && self.uploader.spool_empty()
        {
            let _ = journal.delete();
        }
    }

    /// Queues captures made elsewhere, such as crash captures. The start runs before the
    /// disk thread, so the spool is retried here. `durable`: see `Uploader::submit`.
    pub fn submit_all(&self, captures: Vec<Capture>, durable: bool) -> usize {
        self.retry_disk();
        let submitted = captures.into_iter().filter_map(|c| self.submit(c, durable));
        submitted.count()
    }

    pub fn begin(&self, id: OperationId, name: String, parent: Option<OperationId>, input: Input) {
        self.inject(Fault::Begin);
        let incomplete = body_reason(&input);
        let started_us = elapsed_us();
        self.journal_write(|| JournalRecord::Begin {
            id: id.clone(),
            name: name.clone(),
            parent: parent.clone(),
            input: serde_json::to_value(&input).unwrap_or_default(),
            at_us: Some(started_us),
            unsampled: false,
        });
        if let Some(reason) = &incomplete {
            self.mark_incomplete(&id, reason);
        }
        let mut open = Open::new(name, parent, Some(input));
        (open.incomplete, open.started_us) = (incomplete, Some(started_us));
        if let Ok(mut state) = self.state.lock() {
            state.open.insert(id, open);
        }
    }

    /// The request with its body, which the SDK reads after the begin record,
    /// so a kill while the body arrives still finds the operation (decision
    /// 327). The record has no headers: the reader keeps those of the begin.
    pub fn input(&self, id: &OperationId, input: Input) {
        let state = self.state.lock().ok();
        let Some(name) = state.and_then(|s| Some(s.open.get(id)?.name.clone())) else {
            return;
        };
        self.journal_write(|| {
            let mut value = serde_json::to_value(&input).unwrap_or_default();
            if let Some(headers) = value.pointer_mut("/input/headers") {
                *headers = Value::Array(vec![]);
            }
            JournalRecord::Input {
                id: id.clone(),
                name,
                input: value,
            }
        });
        if let Some(reason) = body_reason(&input) {
            self.mark_incomplete(id, &reason);
        }
        let mut state = self.state.lock();
        if let Some(open) = state.as_mut().ok().and_then(|s| s.open.get_mut(id)) {
            open.input = Some(input);
        }
    }

    pub fn effect(&self, operation: &OperationId, call: Call, result: Value) {
        self.inject(Fault::Effect);
        // Serialized and redacted before the lock, so concurrent requests do not wait on it.
        let at_us = elapsed_us();
        let json = || journal::effect_json(operation, &call, &result, Some(at_us));
        let json = self.journal().and_then(|_| json());
        let json = (json.as_deref()).and_then(|json| self.redacted_effect(json, &call));
        let subjects = (json.as_deref()).map(|json| self.redactor.journal_subjects(json));
        let mut state = self.state.lock();
        let Some(open) = state.as_mut().ok().and_then(|s| s.open.get_mut(operation)) else {
            return;
        };
        if open.effects.len() >= EFFECTS_PER_OPERATION {
            if open.incomplete.is_none() {
                let reason = effects_reason();
                open.incomplete = Some(reason.clone());
                drop(state);
                // So a crash capture from the journal is incomplete too (trial 33).
                let id = operation.clone();
                self.journal_write(|| JournalRecord::Incomplete { id, reason });
            }
            return;
        }
        if let (Some(journal), Some(json)) = (self.journal(), &json) {
            journal.write_record(json, subjects.as_deref().unwrap_or_default());
        }
        open.push(call, result, Some(at_us));
    }

    /// Whether a failure now is captured: it can be sealed, the journal is
    /// open for a crash, and the sink or the spool takes it (decision 290).
    pub fn capturing(&self) -> bool {
        let kept = !self.uploader.drops_failures();
        self.uploader.seal().is_some() && self.journal().is_some() && kept
    }

    /// Keeps the operation in the ring, and captures it when it fails or is sampled. A
    /// capture that waits for overlapping operations (`Pending`) returns no ID.
    pub fn end(&self, id: &OperationId, outcome: Outcome) -> Option<CaptureId> {
        self.inject(Fault::End);
        let error = outcome.error.as_ref();
        let cancelled = error.is_some_and(|e| e.error_type == CANCELLED);
        let ended_us = elapsed_us();
        self.journal_write(|| JournalRecord::end(id, &outcome, Some(ended_us)));
        if let (Some(journal), true) = (self.journal(), id.as_str() == OperationId::STARTUP) {
            journal.end_startup();
        }
        let (target, settled, _out) = {
            let mut state = self.state.lock().ok()?;
            let open = state.open.remove(id)?;
            let (operation, incomplete) = open.operation(id.clone(), outcome, Some(ended_us))?;
            if operation.kind() == OperationKind::Startup {
                state.startup = Some(operation);
                return None;
            }
            let waiting = !state.pending.is_empty();
            let settled = waiting.then(|| state.settle(Some(&operation), Instant::now()));
            // A task runs inside its parent in replay, so it is never a target.
            let (status, error) = (operation.outcome.status, operation.outcome.error.as_ref());
            let captured = operation.kind() != OperationKind::Task
                && self.wants(&operation.name, status, error, || shapes(&operation));
            let mut target = (captured.then(|| state.startup.clone()).flatten()).map(|startup| {
                // Only open operations without a parent: children keep their handling.
                let overlaps = |(_, op): &(&OperationId, &Open)| {
                    op.parent.is_none() && !matches!(op.input, Some(Input::Task {}))
                };
                let waits = self.waits.load(Ordering::Relaxed);
                let open = state.open.iter().filter(|_| waits).filter(overlaps);
                Pending {
                    startup,
                    ring: state.ring.clone(),
                    target: operation.clone(),
                    incomplete,
                    waiting: open.map(|(id, _)| id.clone()).collect(),
                    deadline: Instant::now() + CAPTURE_WAIT,
                }
            });
            // A cancelled operation stopped where no replay can stop it as
            // a prefix (decision 303).
            let out = if cancelled {
                Vec::new()
            } else {
                state.ring.push(operation)
            };
            let later = target.take_if(|p| !p.waiting.is_empty());
            state.pending.extend(later);
            (target, settled, out)
        };
        for capture in settled.into_iter().flatten() {
            self.assemble_pending(capture);
        }
        self.assemble_pending(target?)
    }

    /// The caller dropped the operation before its end: a client disconnected, or a
    /// timeout wraps the handler (decision 303). With a call that waited then, the
    /// operation fails as `cancelled` and holds the calls that the drop ended as calls
    /// with no end, where replay waits. With none, it ends with no capture.
    pub fn cancel(&self, id: &OperationId, error: ErrorIdentity) -> Option<CaptureId> {
        let waited = {
            let mut state = self.state.lock().ok()?;
            let open = state.open.get_mut(id)?;
            open.keep_dropped();
            open.effects.iter().any(|e| e.waited_ms().is_some())
        };
        let outcome = Outcome::new(CANCELLED_STATUS, vec![], Body::Empty, Some(error));
        if !waited {
            self.journal_write(|| JournalRecord::end(id, &outcome, Some(elapsed_us())));
            self.state.lock().ok()?.open.remove(id);
            return None;
        }
        self.end(id, outcome)
    }

    /// Starts the thread that ends a capture's wait at its deadline, so a
    /// capture is never lost when no other operation ends.
    pub fn watch_captures(&'static self) {
        let watch = move || loop {
            let state = self.state.lock().ok();
            let next = state.and_then(|s| s.pending.iter().map(|p| p.deadline).min());
            let now = Instant::now();
            let wait = next.map_or(CAPTURE_WAIT, |at| at.saturating_duration_since(now));
            std::thread::sleep(wait);
            let settle = std::panic::AssertUnwindSafe(|| self.settle_captures(false));
            let _ = std::panic::catch_unwind(settle);
        };
        let thread = std::thread::Builder::new().name("reproit-captures".into());
        self.waits
            .store(thread.spawn(watch).is_ok(), Ordering::Relaxed);
    }

    /// Assembles the captures whose wait is over, or with `all` (at shutdown) every one.
    pub fn settle_captures(&self, all: bool) {
        let now = Instant::now() + if all { CAPTURE_WAIT } else { Duration::ZERO };
        let due = self.state.lock().map(|mut s| s.settle(None, now));
        for capture in due.unwrap_or_default() {
            self.assemble_pending(capture);
        }
    }

    fn assemble_pending(&self, p: Pending) -> Option<CaptureId> {
        let capture = self.assemble((p.startup, p.ring.operations(), p.target, p.incomplete))?;
        self.submit(capture, false)
    }

    /// Marks an open operation as one that replay cannot reproduce in full.
    pub fn mark_incomplete(&self, operation: &OperationId, reason: &str) {
        let (id, text) = (operation.clone(), reason.to_owned());
        self.journal_write(|| JournalRecord::Incomplete { id, reason: text });
        if let Ok(mut state) = self.state.lock()
            && let Some(open) = state.open.get_mut(operation)
        {
            open.incomplete.get_or_insert_with(|| reason.to_owned());
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed) + self.uploader.dropped()
    }

    pub fn captures(&self) -> u64 {
        self.captures.load(Ordering::Relaxed)
    }

    pub fn uploader(&self) -> &Uploader {
        &self.uploader
    }

    fn inject(&self, fault: Fault) {
        let injected = self.settings.fault == Some(fault);
        assert!(!injected, "injected fault: {fault:?}");
    }

    /// Whether a finished operation is captured. It counts against the sampling budget, so
    /// ask once per operation. `shapes` gives the call shapes of a success, one per line.
    pub fn wants(
        &self,
        name: &str,
        status: u16,
        error: Option<&ErrorIdentity>,
        shapes: impl FnOnce() -> String,
    ) -> bool {
        let now = Instant::now();
        if status >= 500 || error.is_some() {
            let key = error.map_or_else(|| format!("{name}:{status}"), ErrorIdentity::key);
            return self.sampler.lock().is_ok_and(|mut sampler| {
                let allowed = sampler.allow(&key, now, Captured::Full);
                if allowed {
                    self.end_boost(&mut sampler, name);
                }
                allowed
            });
        }
        let path = path_digest(name, status, &shapes());
        (self.sampler.lock()).is_ok_and(|mut s| s.allow_success(name, status, path, now))
    }

    /// Captures `target` with operations that the SDK kept: the Node.js SDK keeps its
    /// ring in JavaScript, so a request not captured is never encoded.
    pub fn capture(&self, parts: CaptureParts) -> Option<CaptureId> {
        self.inject(Fault::End);
        self.submit(self.assemble(parts)?, false)
    }

    pub(crate) fn assemble(&self, parts: CaptureParts) -> Option<Capture> {
        assemble_capture(&self.settings, |label| self.capture_id(label), parts)
    }

    pub(crate) fn submit(&self, capture: Capture, durable: bool) -> Option<CaptureId> {
        let mut capture = self.redactor.redact(capture);
        mark_oversized(&mut capture);
        let Ok(bytes) = encode_capture(&capture) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let key = format!("captures/{}.json", capture.id);
        self.uploader.submit(key, &bytes, durable).then_some(())?;
        self.captures.fetch_add(1, Ordering::Relaxed);
        Some(capture.id)
    }

    pub(crate) fn capture_id(&self, label: Label) -> Option<CaptureId> {
        let tag = if label == Label::Failure { 'f' } else { 's' };
        let mut random = [0_u8; 4];
        let _ = getrandom::fill(&mut random);
        let counter = self.next_capture.fetch_add(1, Ordering::Relaxed);
        let text = format!("{tag}-{}-{counter}{}", now_ms(), hex::encode(random));
        CaptureId::try_from(text).ok()
    }
}

/// The startup, the earlier operations, the target, and why replay cannot
/// reproduce the target in full.
pub type CaptureParts = (Operation, Vec<Operation>, Operation, Option<String>);

/// `id` names the capture by its label. A crash capture is assembled with
/// the settings of the recording process (`journal::crash_captures_with`).
pub(crate) fn assemble_capture(
    settings: &RecordSettings,
    id: impl FnOnce(Label) -> Option<CaptureId>,
    (mut startup, earlier, mut target, incomplete): CaptureParts,
) -> Option<Capture> {
    let earlier = earlier.into_iter().filter(|op| op.id != target.id);
    let task = |op: &Operation| op.kind() == OperationKind::Task;
    let (tasks, mut prefix): (Vec<Operation>, Vec<Operation>) = earlier.partition(task);
    let all = prefix.iter().chain([&target, &startup]);
    let mut known: HashSet<OperationId> = all.map(|op| op.id.clone()).collect();
    let mut children: Vec<Operation> = Vec::new();
    for task in tasks {
        if task.parent.as_ref().is_some_and(|p| known.contains(p)) {
            known.insert(task.id.clone());
            children.push(task);
        }
    }
    children.drain(..children.len().saturating_sub(CHILD_OPERATIONS));
    let fail = target.outcome.is_failure();
    let label = if fail { Label::Failure } else { Label::Success };
    // A stream is unsupported even when a limit was also hit, because a
    // larger limit would not make it replay.
    let stream = stream_reason(&target).map(|reason| Replayability::Unsupported { reason });
    // Every capture is made here, also one that the CLI makes from a sealed crash object,
    // so it has the limits that validation checks: a request body that replay cannot send
    // or an operation that lost effects is never `complete` (decision 302).
    let ops = [&mut startup, &mut target].into_iter().chain(&mut prefix);
    // An operation at the effect limit is cut: only what came after is unknown (306).
    let cut_at = |op: &mut Operation| cap_effects(op).then(|| op.id.clone());
    let cut: Vec<OperationId> = ops.chain(&mut children).filter_map(cut_at).collect();
    let limit = |reason: &String| cut.contains(&target.id) && *reason == effects_reason();
    let whole = incomplete.filter(|r| !limit(r));
    let whole = whole.or_else(|| body_reason(&target.input));
    let (reason, none) = (effects_reason(), Vec::new());
    let cut = (!cut.is_empty()).then_some(Replayability::Incomplete { reason, cut });
    let whole = whole.map(|reason| Replayability::Incomplete { reason, cut: none });
    let incomplete = whole.or(cut);
    let replayability = stream.or(incomplete).unwrap_or(Replayability::Complete);
    Some(Capture {
        format: reproit_record::Format::CURRENT,
        id: id(label)?,
        label,
        revision: settings.revision.clone(),
        runtime: settings.runtime.clone(),
        os: reproit_record::Os::HOST,
        sdk_version: settings.sdk_version.clone(),
        request_id: request_id(&target.input),
        captured_at_ms: now_ms(),
        replayability,
        startup,
        prefix,
        expected: target.outcome.clone(),
        expect: reproit_record::Expect::Recorded,
        target,
        children,
        ported: None,
        crash: None,
        mask_key: None,
        subjects: vec![],
    })
}

/// Why the writer stopped recording an operation: a cut, not a whole limit (306).
pub(crate) fn effects_reason() -> String {
    format!("more than {EFFECTS_PER_OPERATION} effects")
}

/// Keeps at most `EFFECTS_PER_OPERATION` effects: the calls with no end, which show where
/// a crash waited, then the first others. A journal from a writer that dropped effects
/// above the limit can hold more (trial 33). True at the limit, where it is cut (306).
fn cap_effects(operation: &mut Operation) -> bool {
    if operation.effects.len() <= EFFECTS_PER_OPERATION {
        return operation.effects.len() == EFFECTS_PER_OPERATION;
    }
    let effects = std::mem::take(&mut operation.effects).into_iter();
    let (missing, ended): (Vec<Effect>, Vec<Effect>) =
        effects.partition(|effect| effect.waited_ms().is_some());
    let missing = missing.into_iter().take(EFFECTS_PER_OPERATION);
    let room = EFFECTS_PER_OPERATION - missing.len();
    operation.effects = ended.into_iter().take(room).chain(missing).collect();
    for (seq, effect) in operation.effects.iter_mut().enumerate() {
        effect.seq = u32::try_from(seq).unwrap_or(u32::MAX);
    }
    true
}

/// Why replay cannot send the request again: its body is above the capture
/// limit, so only its digest is stored.
pub(crate) fn body_reason(input: &Input) -> Option<String> {
    let Input::Http {
        body: Body::Digest { size, .. },
        ..
    } = input
    else {
        return None;
    };
    Some(format!(
        "the request body of {size} bytes is over the capture limit of {BODY_BYTES} bytes"
    ))
}

/// Replay answers a request with one response and sends no later frames,
/// so it cannot reproduce a WebSocket or a server-sent event stream.
fn stream_reason(target: &Operation) -> Option<String> {
    let Input::Http { headers, .. } = &target.input else {
        return None;
    };
    // A header value is a list: `Upgrade: websocket, h2c` or
    // `Content-Type: text/event-stream; charset=utf-8`.
    let has = |list: &[(String, String)], name: &str, split: char, token: &str| {
        let mut named = list.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
        named.any(|(_, v)| v.split(split).any(|t| t.trim().eq_ignore_ascii_case(token)))
    };
    let response = &target.outcome.headers;
    let events = has(response, "content-type", ';', "text/event-stream");
    let stream = if target.outcome.status == 101 || has(headers, "upgrade", ',', "websocket") {
        "the request is a WebSocket upgrade"
    } else if events {
        "the response is a server-sent event stream"
    } else {
        return None;
    };
    Some(format!("{stream}, and replay cannot reproduce a stream"))
}

/// Replay sends each recorded result in one frame, so a capture with a larger effect is incomplete.
pub(crate) fn mark_oversized(capture: &mut Capture) {
    let large = |e: &&Effect| to_canonical(e).map_or(true, |t| t.len() > FRAME_BYTES / 2);
    let oversized = capture.operations().flat_map(|op| &op.effects).find(large);
    let reason = oversized.map(|e| format!("effect {} is above the replay frame limit", e.seq));
    let replays =
        capture.replayability == Replayability::Complete || !capture.replayability.cut().is_empty();
    if let Some(reason) = reason.filter(|_| replays) {
        let cut = vec![];
        capture.replayability = Replayability::Incomplete { reason, cut };
    }
}

/// The call shapes of an operation, one per line: its success path.
pub fn shapes(operation: &Operation) -> String {
    let shapes: Vec<String> = operation.effects.iter().map(|e| e.call.shape()).collect();
    shapes.join("\n")
}

/// `REPROIT_CONFIG`, or `reproit.toml` in the working directory.
fn config_path() -> PathBuf {
    std::env::var("REPROIT_CONFIG").map_or_else(|_| PathBuf::from(config::FILE_NAME), PathBuf::from)
}

/// The exit code of a start that `[capture] required` stops: `EX_CONFIG`.
pub const EXIT_CAPTURE_OFF: i32 = 78;

/// Whether `reproit.toml` asks for capture (decision 256). A file that cannot
/// be read asks for nothing, as with no file.
fn capture_required() -> bool {
    config::capture_required(&std::fs::read_to_string(config_path()).unwrap_or_default())
}

/// Why the start must fail when record mode cannot run for `reason` and `reproit.toml`
/// asks for capture: a config error that a deploy must see (decision 256). With `None` the
/// app runs. The SDK prints it after `reproit: ` and exits with `EXIT_CAPTURE_OFF`.
pub fn required_failure(reason: &str) -> Option<String> {
    let why = format!(
        "[capture] required is set, so the app does not start with capture off: {reason}. To \
         run without capture, set REPROIT_MODE=off"
    );
    capture_required().then_some(why)
}

/// `[capture]`, read once, so replay counts the same failures as record
/// mode. A missing or invalid file gives the defaults.
pub fn capture_rules() -> &'static CaptureRules {
    static RULES: OnceLock<CaptureRules> = OnceLock::new();
    RULES.get_or_init(|| project_config().map(|c| c.capture).unwrap_or_default())
}

/// The `[redact]` rules with no known secrets, for the crypto digests of
/// replay, which has no recorder.
pub fn rules_redactor() -> &'static Redactor {
    static REDACTOR: OnceLock<Redactor> = OnceLock::new();
    REDACTOR.get_or_init(|| Redactor::new(project_config().map(|c| c.redact).unwrap_or_default()))
}

/// The redactor of the project rules with `key` (decision 328).
pub(crate) fn rules_redactor_with(key: [u8; 32]) -> Redactor {
    let rules = project_config().map(|c| c.redact).unwrap_or_default();
    Redactor::with_key(rules, Some(key))
}

fn project_config() -> Option<Config> {
    let path = config_path();
    path.exists().then(|| Config::load(&path).ok()).flatten()
}

impl Ring {
    /// Adds `operation` and gives back the operations that it pushed out.
    /// The caller drops them after it releases the recorder lock: freeing an
    /// operation's effects took most of the time that each request held it.
    pub(crate) fn push(&mut self, operation: Operation) -> Vec<Operation> {
        let size = estimated_size(&operation);
        self.ops.push_back((operation, size));
        self.bytes += size;
        let mut out = Vec::new();
        while (self.ops.len() > PREFIX_OPERATIONS || self.bytes > PREFIX_BYTES)
            && let Some((removed, bytes)) = self.ops.pop_front()
        {
            self.bytes -= bytes;
            out.push(removed);
        }
        out
    }

    pub(crate) fn operations(self) -> Vec<Operation> {
        self.ops.into_iter().map(|(op, _)| op).collect()
    }
}

impl State {
    /// Adds `ended` to each capture that waits for it before its deadline,
    /// then takes the captures that wait for nothing more or whose time is up.
    fn settle(&mut self, ended: Option<&Operation>, now: Instant) -> Vec<Pending> {
        for capture in self.pending.iter_mut().filter(|p| now < p.deadline) {
            if let Some(op) = ended
                && capture.waiting.remove(&op.id)
            {
                drop(capture.ring.push(op.clone()));
            }
        }
        let due = |p: &mut Pending| p.waiting.is_empty() || now >= p.deadline;
        self.pending.extract_if(.., due).collect()
    }
}

/// Estimated without encoding: record mode runs this for every request, and
/// the ring limit needs no precision.
pub(crate) fn estimated_size(operation: &Operation) -> usize {
    let input = match &operation.input {
        Input::Http {
            path,
            headers,
            body,
            ..
        } => path.len() + headers_size(headers) + body_size(body),
        Input::Job { message } => value_size(message),
        _ => 0,
    };
    let effect_size = |effect: &Effect| 64 + call_size(&effect.call) + value_size(effect.result());
    let effects = sum(&operation.effects, effect_size);
    let outcome = headers_size(&operation.outcome.headers) + body_size(&operation.outcome.body);
    256 + operation.name.len() + input + effects + outcome
}

fn sum<I: IntoIterator>(items: I, size: impl Fn(I::Item) -> usize) -> usize {
    items.into_iter().map(size).sum()
}

fn headers_size(headers: &[(String, String)]) -> usize {
    sum(headers, |(name, value)| name.len() + value.len() + 8)
}

fn call_size(call: &Call) -> usize {
    match call {
        Call::Http {
            url, headers, body, ..
        } => url.len() + headers_size(headers) + body_size(body),
        _ => {
            (call.statement()).map_or(64, |(_, text, params)| text.len() + sum(params, value_size))
        }
    }
}

fn body_size(body: &Body) -> usize {
    match body {
        Body::Empty => 16,
        Body::Json { value } => value_size(value),
        Body::Text { text } => text.len(),
        Body::Base64 { data } => data.len(),
        Body::Digest { digest, .. } => digest.len(),
    }
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len() + 2,
        Value::Array(items) => sum(items, value_size) + 2,
        Value::Object(map) => 2 + sum(map, |(key, item)| key.len() + 4 + value_size(item)),
        _ => 8,
    }
}

pub(crate) fn request_id(input: &Input) -> Option<String> {
    let Input::Http { headers, .. } = input else {
        return None;
    };
    let named = |(name, _): &&(String, String)| name.eq_ignore_ascii_case("x-request-id");
    let (_, value) = headers.iter().find(named)?;
    Some(value.chars().take(128).collect())
}

pub(crate) fn now_ms() -> u64 {
    let elapsed = UNIX_EPOCH.elapsed().unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
