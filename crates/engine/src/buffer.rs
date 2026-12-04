//! The record-mode buffer: open operations collect their effects, and each
//! finished operation enters a bounded ring buffer. When an operation fails,
//! or a success is sampled, the buffer assembles a capture from the startup
//! operation, the ring (the prefix), and the operation itself, then redacts
//! it and hands it to the uploader.
//!
//! The SDK calls this from hooked code, so nothing here may block for long or
//! fail the app. The SDK catches panics. The buffer reports problems by
//! dropping the capture and counting it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use reproit_record::config::{self, CaptureRules, Config, SampleRate};
use reproit_record::encode::to_canonical;
use reproit_record::limits::{
    CAPTURE_WAIT, CHILD_OPERATIONS, EFFECTS_PER_OPERATION, EXPIRED_CAPTURES, FRAME_BYTES,
    PREFIX_BYTES, PREFIX_OPERATIONS, RETENTION_DAYS,
};
use reproit_record::{
    Body, Call, Capture, CaptureId, CrashKind, Effect, EffectKind, ErrorIdentity, Input, Label,
    Operation, OperationId, OperationKind, Outcome, Replayability, Revision, encode_capture,
};
use serde_json::Value;

use crate::journal::seal::JournalKey;
use crate::journal::{self, CrashReporter, Journal, Memory, Meta, Open, Record as JournalRecord};
use crate::memory::Cgroup;
use crate::redact::Redactor;
use crate::sample::{Sampler, Sampling, path_digest};
use crate::sink::seal::{PUBLIC_KEY, Seal};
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
    state: Mutex<State>,
    uploader: Uploader,
    pub(crate) journal: OnceLock<Journal>,
    /// Where and how `open_journal` creates the journal, and its key.
    pub(crate) journal_spec: Option<(PathBuf, Meta, usize, JournalKey)>,
    /// The sink that `wanted/` entries are read from and answered in.
    pub(crate) wanted_store: Option<Store>,
    captures: AtomicU64,
    dropped: AtomicU64,
    next_capture: AtomicU64,
    /// A fatal error was journaled: the journal must stay for its reader.
    fatal_seen: AtomicBool,
    /// A thread ends a capture's wait by time (`watch_captures`).
    waits: AtomicBool,
}

#[derive(Default)]
struct State {
    open: HashMap<OperationId, Open>,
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

/// A capture whose target ended while other operations were open. Each
/// joins its prefix when it ends, until the deadline.
struct Pending {
    startup: Operation,
    ring: Ring,
    target: Operation,
    incomplete: Option<String>,
    waiting: HashSet<OperationId>,
    deadline: Instant,
}

/// Which process a recorder runs in. The app sends the spooled captures, and
/// `reproit run` only adds to the spool, so one outage gives one warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Process {
    App,
    Supervisor,
}

/// The revision for record mode: the one the build embedded, else
/// `REPROIT_REVISION` at start. Without a valid one, record mode stays off and
/// the app runs (the caller prints the reason once).
fn record_revision(embedded: &str) -> Result<Revision, String> {
    let revision = match embedded {
        "" => std::env::var("REPROIT_REVISION").unwrap_or_default(),
        embedded => embedded.to_owned(),
    };
    let hint = "Set REPROIT_REVISION to the git commit SHA when you build or start the app";
    Revision::try_from(revision).map_err(|error| format!("{error}. {hint}"))
}

/// Microseconds since the engine first ran in this process: the clock of
/// `Span`. It is monotonic, so a wall clock change cannot reorder operations.
pub fn elapsed_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

impl Recorder {
    /// The recorder the SDKs use: `reproit.toml` from `REPROIT_CONFIG` or the
    /// working directory (defaults when there is none), its sink, and the
    /// fault switch `REPROIT_FAULT`. It first reports the crashes of ended
    /// processes, then starts this process's journal.
    pub fn from_environment(revision: &str, runtime: &str, sdk: &str) -> Result<Self, String> {
        let (key, warning) = JournalKey::from_environment();
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        let key = key.map_err(|error| eprintln!("reproit: no crash journal: {error}"));
        let recorder = Recorder::configured(revision, runtime, sdk, Process::App)?;
        let reporter = CrashReporter::new(journal::dir(), recorder, key.clone().ok());
        // Here and not in `configured`: `reproit run` reads the same
        // settings as its app, and the README promises one line each.
        if reporter.recorder.uploader.seal().is_none() {
            eprintln!("reproit: {PUBLIC_KEY} is not set: captures are not uploaded or written");
        }
        if let Some(warning) = crate::redact::key_warning() {
            eprintln!("{warning}");
        }
        let ended = reporter.report_ended(&CrashKind::Unknown, Memory::default());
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
            started_at_ms: now_ms(),
            memory_limit_bytes: Cgroup::of_self().and_then(|cgroup| cgroup.limit_bytes()),
        };
        let bytes = journal::size_for(meta.memory_limit_bytes, capture_rules().journal_mib);
        recorder.journal_spec = key.ok().map(|key| (dir, meta, bytes, key));
        recorder.open_journal(None);
        Ok(recorder)
    }

    pub(crate) fn configured(
        revision: &str,
        runtime: &str,
        sdk: &str,
        process: Process,
    ) -> Result<Self, String> {
        let (revision, config_path) = (record_revision(revision)?, config_path());
        let loaded = config_path.exists().then(|| Config::load(&config_path));
        let config = loaded.transpose().map_err(|error| error.to_string())?;
        let parent = config_path.parent().filter(|p| !p.as_os_str().is_empty());
        let root = parent.unwrap_or(Path::new("."));
        let sink = config.as_ref().and_then(|c| c.sink.as_ref());
        let store = Store::open(sink, root).map_err(|error| error.to_string())?;
        let wanted_store = Store::open(sink, root).ok();
        // On its own thread, so a large `dir` sink never slows the start.
        if let (Process::App, Ok(store)) = (process, Store::open(sink, root)) {
            let days = sink.map_or(RETENTION_DAYS, config::Sink::retention_days);
            let cutoff_ms = now_ms().saturating_sub(u64::from(days) * 86_400_000);
            let expire = move || store.delete_expired(cutoff_ms, EXPIRED_CAPTURES);
            let _ = std::thread::Builder::new()
                .name("reproit-retention".into())
                .spawn(expire);
        }
        let public_key = sink.and_then(|sink| sink.public_key.as_deref());
        let seal = public_key.map(Seal::parse).transpose();
        let seal = seal.map_err(|error| error.to_string())?;
        let fault = std::env::var("REPROIT_FAULT").ok().map(Value::String);
        let fault: Option<Fault> = fault.and_then(|name| serde_json::from_value(name).ok());
        let sample = config.as_ref().map_or(SampleRate::ALL, |c| c.record.sample);
        let redact = config.map(|c| c.redact).unwrap_or_default();
        let redactor = Redactor::new(redact);
        let settings = RecordSettings {
            revision,
            runtime: runtime.to_owned(),
            sdk_version: sdk.to_owned(),
            fault,
        };
        let spool = journal::dir().join("spool");
        let fault_sink = fault == Some(Fault::Sink);
        let uploader = match process {
            Process::App => Uploader::start(store, spool, SPOOL_RETRY, fault_sink, seal),
            Process::Supervisor => Uploader::start_without_spool_retry(store, spool, seal),
        };
        let mut recorder = Recorder::new(settings, redactor, uploader);
        recorder.wanted_store = wanted_store;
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
            wanted_store: None,
            captures: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            next_capture: AtomicU64::new(0),
            fatal_seen: AtomicBool::new(false),
            waits: AtomicBool::new(false),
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

    /// The record is made only when there is a journal. See `journal_json`.
    pub(crate) fn journal_write(&self, record: impl FnOnce() -> JournalRecord) {
        if self.journal().is_some()
            && let Ok(json) = serde_json::to_vec(&record())
        {
            self.journal_json(&json, false);
        }
    }

    /// Writes one journal record after redaction, which parses it only on a
    /// scan hit or with `force`. The Node.js SDK sends the records that it
    /// must not write itself here.
    pub fn journal_json(&self, json: &[u8], force: bool) {
        if let Some(journal) = self.journal()
            && let Some(redacted) = self.redactor.journal(json, force)
        {
            let subjects = self.redactor.journal_subjects(&redacted);
            journal.write_record(&redacted, &subjects);
        }
    }

    /// The redactor of this process, for the Node.js SDK's journal scan.
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// A fatal error the process sees before it ends: a panic that may abort,
    /// or an uncaught exception.
    pub fn fatal(&self, operation: Option<&OperationId>, error: &ErrorIdentity) {
        self.fatal_seen.store(true, Ordering::Relaxed);
        let (id, error) = (operation.cloned(), error.clone());
        self.journal_write(|| JournalRecord::Fatal { id, error });
    }

    /// The process ends cleanly: its journal holds no crash.
    pub fn mark_clean(&self) {
        if let Some(journal) = self.journal() {
            journal.mark_clean();
        }
    }

    /// The process ends cleanly after its drain. The journal is marked clean,
    /// and deleted when no operation is unfinished, no fatal error was seen,
    /// `keep` is false (the Node.js SDK tracks its own operations), and the
    /// spool is empty. Otherwise it stays for a later reader, as before.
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

    /// Queues captures made elsewhere, such as crash captures from a journal.
    /// Returns how many were queued. The supervisor has no wanted thread, so
    /// its spool is retried here.
    pub fn submit_all(&self, captures: Vec<Capture>) -> usize {
        self.retry_disk();
        captures.into_iter().filter_map(|c| self.submit(c)).count()
    }

    pub fn begin(&self, id: OperationId, name: String, parent: Option<OperationId>, input: Input) {
        self.inject(Fault::Begin);
        let incomplete = matches!(&input, Input::Http { body, .. } if body.is_digest_only())
            .then(|| "inbound body above its limit".to_owned());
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

    /// Records one finished call. The position in completion order is the
    /// effect's `seq`.
    pub fn effect(&self, operation: &OperationId, call: Call, result: Value) {
        self.inject(Fault::Effect);
        // Serialized and redacted before the lock, so concurrent requests do
        // not wait on it. An environment value or a crypto output (a signed token,
        // a password hash) is a secret that no scan knows yet.
        let json = self
            .journal()
            .and_then(|_| journal::effect_json(operation, &call, &result));
        let json = json.as_ref().and_then(|json| match call.kind() {
            // No text that a rule masks, and capture redaction never changes them.
            EffectKind::Clock | EffectKind::Random | EffectKind::Timer | EffectKind::Spawn => {
                Some(Cow::Borrowed(json.as_bytes()))
            }
            _ => self.redactor.journal(
                json.as_bytes(),
                matches!(call, Call::Env { .. } | Call::Crypto { .. }),
            ),
        });
        let subjects = (json.as_deref()).map(|json| self.redactor.journal_subjects(json));
        let mut state = self.state.lock();
        let Some(open) = state.as_mut().ok().and_then(|s| s.open.get_mut(operation)) else {
            return;
        };
        if open.effects.len() >= EFFECTS_PER_OPERATION {
            open.incomplete = Some(format!("more than {EFFECTS_PER_OPERATION} effects"));
            return;
        }
        if let (Some(journal), Some(json)) = (self.journal(), &json) {
            journal.write_record(json, subjects.as_deref().unwrap_or_default());
        }
        open.push(call, result, Some(elapsed_us()));
    }

    /// Finishes an operation and keeps it in the ring buffer. Captures it when
    /// it fails or is sampled, and returns the capture ID. A capture whose
    /// target overlapped open operations waits for them (`Pending`), and then
    /// no ID is returned.
    pub fn end(&self, id: &OperationId, outcome: Outcome) -> Option<CaptureId> {
        self.inject(Fault::End);
        let ended_us = elapsed_us();
        self.journal_write(|| JournalRecord::End {
            id: id.clone(),
            status: outcome.status,
            error: outcome.error.clone(),
            at_us: Some(ended_us),
        });
        if let (Some(journal), true) = (self.journal(), id.as_str() == OperationId::STARTUP) {
            journal.end_startup();
        }
        let (target, settled) = {
            let mut state = self.state.lock().ok()?;
            let open = state.open.remove(id)?;
            let (operation, incomplete) = open.operation(id.clone(), outcome, Some(ended_us))?;
            if operation.kind() == OperationKind::Startup {
                state.startup = Some(operation);
                return None;
            }
            let waiting = !state.pending.is_empty();
            let settled = waiting.then(|| state.settle(Some(&operation), Instant::now()));
            // A task runs inside its parent in replay, so it is never a target. A
            // failing task shows up as a failure of its parent or as a child.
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
            state.ring.push(operation);
            let later = target.take_if(|p| !p.waiting.is_empty());
            state.pending.extend(later);
            (target, settled)
        };
        for capture in settled.into_iter().flatten() {
            self.assemble_pending(capture);
        }
        self.assemble_pending(target?)
    }

    /// Starts the thread that ends a capture's wait at its deadline, so a
    /// capture is never lost when no other operation ends. The Rust SDK
    /// calls it once in record mode.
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

    /// Assembles the captures whose wait is over, or with `all` every one
    /// (at shutdown: no deadline is later than now plus `CAPTURE_WAIT`).
    pub fn settle_captures(&self, all: bool) {
        let now = Instant::now() + if all { CAPTURE_WAIT } else { Duration::ZERO };
        let due = self.state.lock().map(|mut s| s.settle(None, now));
        for capture in due.unwrap_or_default() {
            self.assemble_pending(capture);
        }
    }

    fn assemble_pending(&self, capture: Pending) -> Option<CaptureId> {
        let (startup, target) = (capture.startup, capture.target);
        let earlier = capture.ring.operations();
        self.submit(self.assemble(startup, earlier, target, capture.incomplete)?)
    }

    /// Marks an open operation as one that replay cannot reproduce in full.
    pub fn mark_incomplete(&self, operation: &OperationId, reason: &str) {
        self.journal_write(|| JournalRecord::Incomplete {
            id: operation.clone(),
            reason: reason.to_owned(),
        });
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

    pub fn uploaded(&self) -> u64 {
        self.uploader.uploaded()
    }

    pub fn uploader(&self) -> &Uploader {
        &self.uploader
    }

    fn inject(&self, fault: Fault) {
        assert!(
            self.settings.fault != Some(fault),
            "injected fault: {fault:?}"
        );
    }

    /// Whether a finished operation with this route, status, and failure is
    /// captured. It counts against the sampling budget, so ask once per
    /// operation. `shapes` gives the call shapes of a success, one per line.
    /// The Node.js SDK asks first and encodes only what is captured.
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
            let Ok(mut sampler) = self.sampler.lock() else {
                return false;
            };
            let allowed = sampler.allow_failure(&key, now);
            if allowed {
                self.end_boost(&mut sampler, name);
            }
            return allowed;
        }
        let path = path_digest(name, status, &shapes());
        let mut sampler = self.sampler.lock();
        (sampler.as_mut()).is_ok_and(|s| s.allow_success(name, status, path, now))
    }

    /// Captures `target` with the startup operation and the earlier operations
    /// an SDK kept itself (the Node.js SDK keeps its ring of recent operations
    /// in JavaScript, so a request that is not captured is never encoded).
    pub fn capture(
        &self,
        startup: Operation,
        earlier: Vec<Operation>,
        target: Operation,
        incomplete: Option<String>,
    ) -> Option<CaptureId> {
        self.inject(Fault::End);
        self.submit(self.assemble(startup, earlier, target, incomplete)?)
    }

    pub(crate) fn assemble(
        &self,
        startup: Operation,
        earlier: Vec<Operation>,
        target: Operation,
        incomplete: Option<String>,
    ) -> Option<Capture> {
        let id = |label| self.capture_id(label);
        assemble_capture(&self.settings, id, startup, earlier, target, incomplete)
    }

    pub(crate) fn submit(&self, capture: Capture) -> Option<CaptureId> {
        let mut capture = self.redactor.redact(capture);
        mark_oversized(&mut capture);
        let Ok(bytes) = encode_capture(&capture) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let key = format!("captures/{}.json", capture.id);
        self.uploader.submit(key, &bytes).then_some(())?;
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

/// A capture from the startup, the operations before the target, and the
/// target. `id` names it by its label. A crash capture from a sealed crash
/// object is made with no recorder (`journal::sealed_crash`).
pub(crate) fn assemble_capture(
    settings: &RecordSettings,
    id: impl FnOnce(Label) -> Option<CaptureId>,
    startup: Operation,
    earlier: Vec<Operation>,
    target: Operation,
    incomplete: Option<String>,
) -> Option<Capture> {
    let earlier = earlier.into_iter().filter(|op| op.id != target.id);
    let task = |op: &Operation| op.kind() == OperationKind::Task;
    let (tasks, prefix): (Vec<Operation>, Vec<Operation>) = earlier.partition(task);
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
    let label = if target.outcome.is_failure() {
        Label::Failure
    } else {
        Label::Success
    };
    Some(Capture {
        id: id(label)?,
        label,
        revision: settings.revision.clone(),
        runtime: settings.runtime.clone(),
        sdk_version: settings.sdk_version.clone(),
        request_id: request_id(&target.input),
        captured_at_ms: now_ms(),
        replayability: incomplete.map_or(Replayability::Complete, |reason| {
            Replayability::Incomplete { reason }
        }),
        startup,
        prefix,
        expected: target.outcome.clone(),
        target,
        children,
        ported: None,
        crash: None,
        wanted: false,
        mask_key: None,
        subjects: vec![],
    })
}

/// Replay sends each recorded result in one frame, so a capture with a
/// larger effect is incomplete.
pub(crate) fn mark_oversized(capture: &mut Capture) {
    let large = |e: &&Effect| to_canonical(e).map_or(true, |t| t.len() > FRAME_BYTES / 2);
    let oversized = capture.operations().flat_map(|op| &op.effects).find(large);
    if let Some(effect) = oversized
        && capture.replayability == Replayability::Complete
    {
        capture.replayability = Replayability::Incomplete {
            reason: format!("effect {} is above the replay frame limit", effect.seq),
        };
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

/// `[capture]` from `reproit.toml`, read once. Both modes use it, so replay
/// counts the same failures as record mode. No file, or a file that is not
/// valid, gives the defaults.
pub fn capture_rules() -> &'static CaptureRules {
    static RULES: OnceLock<CaptureRules> = OnceLock::new();
    RULES.get_or_init(|| {
        project_config()
            .map(|config| config.capture)
            .unwrap_or_default()
    })
}

/// A redactor with the `[redact]` rules and no known secrets, for the crypto
/// digests of replay, which has no recorder.
pub fn rules_redactor() -> &'static Redactor {
    static REDACTOR: OnceLock<Redactor> = OnceLock::new();
    REDACTOR.get_or_init(|| Redactor::new(project_config().map(|c| c.redact).unwrap_or_default()))
}

fn project_config() -> Option<Config> {
    let path = config_path();
    path.exists().then(|| Config::load(&path).ok()).flatten()
}

impl Ring {
    pub(crate) fn push(&mut self, operation: Operation) {
        let size = estimated_size(&operation);
        self.ops.push_back((operation, size));
        self.bytes += size;
        while (self.ops.len() > PREFIX_OPERATIONS || self.bytes > PREFIX_BYTES)
            && let Some((_, removed)) = self.ops.pop_front()
        {
            self.bytes -= removed;
        }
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
                capture.ring.push(op.clone());
            }
        }
        let due = |p: &mut Pending| p.waiting.is_empty() || now >= p.deadline;
        self.pending.extract_if(.., due).collect()
    }
}

/// The encoded size of an operation, estimated without encoding it: record
/// mode runs this for every request, and the ring limit needs no precision.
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
    let effect_size = |effect: &Effect| 64 + call_size(&effect.call) + value_size(&effect.result);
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
        Call::Database { sql, params } => sql.len() + sum(params, value_size),
        Call::Cache { command, args } => command.len() + sum(args, value_size),
        _ => 64,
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
mod tests {
    #[test]
    fn a_missing_or_invalid_revision_names_the_variable() {
        assert_eq!(
            super::record_revision("abcdef0").unwrap().as_str(),
            "abcdef0"
        );
        for bad in ["0", "ABCDEF0", "not-a-sha"] {
            let reason = super::record_revision(bad).unwrap_err();
            assert!(reason.contains("REPROIT_REVISION"), "{reason}");
        }
    }

    use reproit_record::config::JsonPath;
    use reproit_record::{Body, ErrorIdentity, digest};
    use serde_json::json;

    use super::*;
    use crate::sink::Store;
    use crate::test_support::http_input;
    use crate::test_support::{keys, opened};

    fn recorder(dir: &std::path::Path) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let fields = vec![JsonPath::try_from("$.email".to_owned()).unwrap()];
        let rules = reproit_record::config::Redact {
            fields,
            ..Default::default()
        };
        Recorder::new(
            settings,
            Redactor::new(rules),
            Uploader::start(
                Store::Local(dir.to_path_buf()),
                dir.join("spool"),
                SPOOL_RETRY,
                false,
                Some(keys().0.clone()),
            ),
        )
    }

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    fn run(
        recorder: &Recorder,
        op: &str,
        status: u16,
        error: Option<ErrorIdentity>,
    ) -> Option<CaptureId> {
        recorder.begin(
            id(op),
            "POST /todos".into(),
            None,
            http_input("POST", "/todos", json!({"email": "a@b.io"})),
        );
        recorder.effect(
            &id(op),
            Call::Clock {
                source: "wall".into(),
            },
            json!(1),
        );
        recorder.end(&id(op), Outcome::new(status, vec![], Body::Empty, error))
    }

    fn wait_for_file(path: &std::path::Path) -> Vec<u8> {
        for _ in 0..300 {
            if let Ok(bytes) = std::fs::read(path) {
                return bytes;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("{} was not written", path.display());
    }

    #[test]
    fn failure_capture_has_startup_prefix_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = recorder(dir.path());
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
        for index in 0..3 {
            run(&recorder, &format!("h{index}"), 201, None);
        }
        let failure = run(&recorder, "h9", 500, None).expect("failure is captured");
        let bytes = wait_for_file(&dir.path().join(format!("captures/{failure}.json")));
        let capture = opened(&bytes);
        assert_eq!(capture.label, Label::Failure);
        assert_eq!(capture.prefix.len(), 3);
        assert_eq!(capture.startup.id.as_str(), "startup");
        assert!(
            !encode_capture(&capture)
                .unwrap()
                .windows(6)
                .any(|w| w == b"a@b.io")
        );
    }

    #[test]
    fn fault_names_parse_in_lowercase_only() {
        let parse = |name: &str| serde_json::from_value::<Fault>(json!(name)).ok();
        assert_eq!(parse("begin"), Some(Fault::Begin));
        assert_eq!(parse("effect"), Some(Fault::Effect));
        assert_eq!(parse("end"), Some(Fault::End));
        assert_eq!(parse("sink"), Some(Fault::Sink));
        assert_eq!(parse("Begin"), None);
        assert_eq!(parse("other"), None);
    }

    #[test]
    fn second_failure_with_same_identity_is_rate_limited() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = recorder(dir.path());
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
        assert!(run(&recorder, "h1", 500, None).is_some());
        assert!(run(&recorder, "h2", 500, None).is_none());
    }

    fn operation(op: &str) -> Operation {
        Operation {
            id: id(op),
            name: "x".into(),
            parent: None,
            input: Input::Task {},
            effects: vec![],
            outcome: Outcome::new(200, vec![], Body::Empty, None),
            span: None,
        }
    }

    #[test]
    fn ring_holds_at_most_the_prefix_limit() {
        let mut ring = Ring::default();
        for index in 0..PREFIX_OPERATIONS + 5 {
            ring.push(operation(&format!("h{index}")));
        }
        assert_eq!(ring.ops.len(), PREFIX_OPERATIONS);
        assert_eq!(ring.ops.front().unwrap().0.id.as_str(), "h5");
    }

    /// A recorder whose startup ended, and its failure captures by prefix.
    fn started(dir: &std::path::Path) -> Recorder {
        let recorder = recorder(dir);
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
        recorder
    }

    fn failure_capture(dir: &std::path::Path, wait: std::time::Duration) -> Capture {
        let start = Instant::now();
        while start.elapsed() < wait {
            let found = std::fs::read_dir(dir.join("captures"))
                .into_iter()
                .flatten();
            let mut found = found.map(|e| e.unwrap().path());
            let failure = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().starts_with("f-");
            if let Some(path) = found.find(failure) {
                return opened(&wait_for_file(&path));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("no failure capture in {}", dir.display());
    }

    fn prefix_ids(capture: &Capture) -> Vec<&str> {
        capture.prefix.iter().map(|op| op.id.as_str()).collect()
    }

    /// An outside trial: the order that took the last unit ended after the
    /// failing order, so the prefix missed it and seeded replay gave a false
    /// `fixed`. An operation open at the target's end now joins the prefix.
    #[test]
    fn a_capture_waits_for_the_operations_that_overlapped_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = started(dir.path());
        recorder.waits.store(true, Ordering::Relaxed);
        let input = http_input("POST", "/orders", json!({}));
        recorder.begin(id("other"), "POST /orders".into(), None, input);
        assert!(run(&recorder, "target", 500, None).is_none(), "it waits");
        // This one starts after the target ended: it does not belong.
        run(&recorder, "later", 201, None);
        recorder.end(&id("other"), Outcome::new(201, vec![], Body::Empty, None));
        let capture = failure_capture(dir.path(), std::time::Duration::from_secs(3));
        assert_eq!(prefix_ids(&capture), ["other"]);
        let (other, target) = (
            capture.prefix[0].span.unwrap(),
            capture.target.span.unwrap(),
        );
        assert!(other.start_us <= target.start_us && other.end_us > target.end_us);
    }

    #[test]
    fn the_wait_ends_at_its_limit_and_at_shutdown() {
        let now = Instant::now();
        let pending = || State {
            pending: vec![Pending {
                startup: operation("startup"),
                ring: Ring::default(),
                target: operation("target"),
                incomplete: None,
                waiting: HashSet::from([id("other")]),
                deadline: now + CAPTURE_WAIT,
            }],
            ..State::default()
        };
        let mut waiting = pending();
        assert!(waiting.settle(Some(&operation("x")), now).is_empty());
        assert!(waiting.settle(None, now + CAPTURE_WAIT / 2).is_empty());
        let just_before = now + CAPTURE_WAIT.saturating_sub(std::time::Duration::from_micros(1));
        let due = waiting.settle(Some(&operation("other")), just_before);
        assert_eq!((due.len(), due[0].ring.ops.len()), (1, 1));
        assert!(waiting.pending.is_empty());
        let beyond = now + CAPTURE_WAIT + std::time::Duration::from_millis(1);
        for late in [now + CAPTURE_WAIT, beyond] {
            let due = pending().settle(Some(&operation("other")), late);
            assert_eq!((due.len(), due[0].ring.ops.len()), (1, 0), "{late:?}");
        }
        // Shutdown assembles a capture that still waits.
        let dir = tempfile::tempdir().unwrap();
        let recorder = started(dir.path());
        recorder.waits.store(true, Ordering::Relaxed);
        let input = http_input("POST", "/orders", json!({}));
        recorder.begin(id("other"), "POST /orders".into(), None, input);
        assert!(run(&recorder, "target", 500, None).is_none());
        recorder.settle_captures(true);
        let capture = failure_capture(dir.path(), std::time::Duration::from_secs(3));
        assert_eq!(capture.prefix.len(), 0);
    }

    /// No other operation ends: the capture thread ends the wait by time.
    #[test]
    fn a_waiting_capture_is_assembled_without_more_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let recorder: &'static Recorder = Box::leak(Box::new(started(dir.path())));
        recorder.watch_captures();
        let input = http_input("POST", "/orders", json!({}));
        recorder.begin(id("other"), "POST /orders".into(), None, input);
        assert!(run(recorder, "target", 500, None).is_none());
        let ended = Instant::now();
        let capture = failure_capture(dir.path(), CAPTURE_WAIT * 3);
        let waited = ended.elapsed();
        assert!(
            waited + std::time::Duration::from_millis(50) >= CAPTURE_WAIT,
            "{waited:?}"
        );
        assert!(capture.prefix.is_empty(), "the open operation stays out");
    }

    #[test]
    fn effects_above_limit_mark_operation_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = recorder(dir.path());
        recorder.begin(id("h1"), "x".into(), None, Input::Task {});
        for _ in 0..=EFFECTS_PER_OPERATION {
            recorder.effect(
                &id("h1"),
                Call::Clock {
                    source: "wall".into(),
                },
                json!(1),
            );
        }
        let state = recorder.state.lock().unwrap();
        let open = &state.open[&id("h1")];
        assert_eq!(open.effects.len(), EFFECTS_PER_OPERATION);
        assert!(open.incomplete.is_some());
    }

    /// A recorder with a journal in `dir/journal` and its spool there.
    fn journaled(dir: &std::path::Path, store: Store) -> Recorder {
        let mut recorder = recorder(dir);
        recorder.uploader = Uploader::start(
            store,
            dir.join("journal/spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        let meta = journal::Meta {
            revision: "abcdef0".into(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            pid: 1,
            started_at_ms: 1,
            memory_limit_bytes: None,
        };
        let key = JournalKey::random().unwrap();
        let journal = Journal::create(&dir.join("journal"), &meta, 32 << 20, &key, None).unwrap();
        recorder.journal = OnceLock::from(journal);
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
        recorder
    }

    fn files(dir: &std::path::Path) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        entries
            .flat_map(|path| {
                if path.is_dir() {
                    files(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    /// Only the app user can read the file (decision 48): mode 0600 in a
    /// 0700 directory, or one ACL entry on Windows.
    fn assert_private(path: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode =
                |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode(path) & 0o777, 0o600, "{}", path.display());
            assert_eq!(
                mode(path.parent().unwrap()) & 0o777,
                0o700,
                "{}",
                path.display()
            );
        }
        #[cfg(windows)]
        {
            let output = std::process::Command::new("icacls")
                .arg(path)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let entries = text.lines().filter(|line| line.contains(":(")).count();
            assert_eq!(entries, 1, "{text}");
            assert!(text.contains(":(F)") && !text.contains("(I)"), "{text}");
        }
    }

    #[test]
    fn the_journal_and_the_spool_hold_no_secret_and_crash_masks_still_match() {
        let dir = tempfile::tempdir().unwrap();
        // A store that is a file: every upload fails, so captures go to the spool.
        std::fs::write(dir.path().join("store"), b"").unwrap();
        let recorder = journaled(dir.path(), Store::Local(dir.path().join("store")));
        let (token, email, password) = ("tok-auth-9f8e7d", "alice@corp.io", "env-pw-5ecret");
        let mut input = http_input("POST", "/login", json!({"email": email}));
        if let Input::Http { headers, .. } = &mut input {
            headers.push(("authorization".into(), format!("Bearer {token}")));
        }
        let sql = "SELECT id FROM users WHERE email = $1 AND key = $2";
        // h1 fails, and its capture goes to the spool. h2 is open: a crash.
        for op in ["h1", "h2"] {
            recorder.begin(id(op), "POST /login".into(), None, input.clone());
            let env = Call::Env {
                name: "DB_KEY".into(),
            };
            recorder.effect(&id(op), env, json!({"ok": {"value": password}}));
            let params = vec![json!(email), json!(password)];
            let query = Call::Database {
                sql: sql.into(),
                params,
            };
            recorder.effect(&id(op), query, json!({"ok": {"rows": []}}));
            let (input_digest, key_digest) =
                (digest(token.as_bytes()), digest(password.as_bytes()));
            let op_name = "jwt_verify".into();
            let crypto = Call::Crypto {
                op: op_name,
                input_digest,
                key_digest,
            };
            recorder.effect(&id(op), crypto, json!({"ok": true}));
        }
        recorder.end(&id("h1"), Outcome::new(500, vec![], Body::Empty, None));
        recorder.uploader().drain(std::time::Duration::ZERO);
        let spooled = || recorder.uploader().spooled() == 1;
        for _ in 0..500 {
            if spooled() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let written = files(&dir.path().join("journal"));
        assert_eq!(
            written.len(),
            2,
            "the journal and one spool file: {written:?}"
        );
        let key = recorder.journal().unwrap().key();
        for path in &written {
            assert_private(path);
            let bytes = journal_bytes(path);
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if path.extension().unwrap() == "journal" {
                assert!(!text.contains("POST /login"), "the journal is sealed");
                text = journal::record_texts(&bytes, key).unwrap().concat();
                assert!(text.contains("POST /login"), "{text}");
            }
            let digests = [digest(token.as_bytes()), digest(password.as_bytes())];
            for secret in [token, email, password, &digests[0], &digests[1]] {
                assert!(!text.contains(secret), "{secret} in {}", path.display());
            }
        }
        let journal = written
            .iter()
            .find(|p| p.extension().unwrap() == "journal")
            .unwrap();
        assert_crash_replays(&recorder, journal, sql);
    }

    /// A crash capture from the journal, redacted again: the app in replay
    /// gets the masks and makes calls with the recorded keys.
    fn assert_crash_replays(recorder: &Recorder, journal: &std::path::Path, sql: &str) {
        let token = "tok-auth-9f8e7d";
        let key = recorder.journal().unwrap().key();
        let recovered = journal::read(&journal_bytes(journal), Some(key)).unwrap();
        let crash = journal::crash_captures(
            recovered,
            reproit_record::CrashSource::Crashed,
            &CrashKind::Unknown,
            None,
            None,
            recorder,
        )
        .pop()
        .unwrap();
        let capture = recorder.redactor.redact(crash);
        let Input::Http { headers, body, .. } = &capture.target.input else {
            panic!("http")
        };
        let auth = headers.iter().find(|(name, _)| name == "authorization");
        let masked_token = auth.unwrap().1.strip_prefix("Bearer ").unwrap().to_owned();
        let masked_email = body
            .to_bytes()
            .map(|b| serde_json::from_slice::<Value>(&b).unwrap());
        let masked_email = masked_email.unwrap()["email"].clone();
        let effects = &capture.target.effects;
        let masked_key = effects[0].result["ok"]["value"].clone();
        let replayed = [
            Call::Database {
                sql: sql.into(),
                params: vec![masked_email, masked_key.clone()],
            },
            Call::Crypto {
                op: "jwt_verify".into(),
                input_digest: crate::redact::crypto_digest(masked_token.as_bytes()),
                key_digest: crate::redact::crypto_digest(masked_key.as_str().unwrap().as_bytes()),
            },
        ];
        for (effect, call) in effects[1..].iter().zip(replayed) {
            assert_eq!(
                effect.call_key,
                call.key(),
                "{:?} against {call:?}",
                effect.call
            );
        }
        assert_eq!(masked_token, recorder.redactor.mask(token));
    }

    fn journal_bytes(path: &std::path::Path) -> Vec<u8> {
        let file = std::fs::File::open(path).unwrap();
        crate::memory::map_read(&file).unwrap().to_vec()
    }

    #[test]
    fn a_clean_end_deletes_the_journal_only_when_nothing_is_left() {
        let journal_files = |dir: &std::path::Path| {
            let all = files(&dir.join("journal"));
            all.iter()
                .filter(|p| p.extension().unwrap() == "journal")
                .count()
        };
        let finish = |open: bool, spooled: bool, keep: bool| {
            let dir = tempfile::tempdir().unwrap();
            let recorder = journaled(dir.path(), Store::Local(dir.path().join("sink")));
            recorder.begin(id("h1"), "GET /x".into(), None, Input::Task {});
            if !open {
                recorder.end(&id("h1"), Outcome::new(200, vec![], Body::Empty, None));
            }
            if spooled {
                std::fs::create_dir_all(dir.path().join("journal/spool")).unwrap();
                std::fs::write(dir.path().join("journal/spool/1-1-1.capture"), b"k\n{}").unwrap();
            }
            recorder.finish_clean(keep);
            journal_files(dir.path())
        };
        assert_eq!(
            finish(false, false, false),
            0,
            "a clean end with nothing left"
        );
        assert_eq!(finish(true, false, false), 1, "an unfinished operation");
        assert_eq!(finish(false, true, false), 1, "a capture in the spool");
        assert_eq!(finish(false, false, true), 1, "the SDK keeps it");
    }
}
