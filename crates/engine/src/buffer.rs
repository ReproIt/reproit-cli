//! The record-mode buffer: open operations collect their effects, and each
//! finished operation enters a bounded ring buffer. When an operation fails,
//! or a success is sampled, the buffer assembles a capture from the startup
//! operation, the ring (the prefix), and the operation itself, then redacts
//! it and hands it to the uploader.
//!
//! The SDK calls this from hooked code, so nothing here may block for long or
//! fail the app. The SDK catches panics; the buffer reports problems by
//! dropping the capture and counting it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use std::path::{Path, PathBuf};

use reproit_record::config::{self, Config, JsonPath};
use reproit_record::encode::to_canonical;
use reproit_record::limits::{
    CHILD_OPERATIONS, EFFECTS_PER_OPERATION, FRAME_BYTES, PREFIX_BYTES, PREFIX_OPERATIONS,
};
use reproit_record::{
    Call, Capture, CaptureId, CrashKind, CrashSource, Effect, ErrorIdentity, Input, Label,
    Operation, OperationId, OperationKind, Outcome, Replayability, Revision, encode_capture,
};
use serde_json::Value;

use crate::journal::{self, CrashCapture, Journal, Meta, Record as JournalRecord};
use crate::memory::Cgroup;
use crate::redact::Redactor;
use crate::sample::Sampler;
use crate::sink::{Store, Uploader};

/// A fault the SDK fault tests inject through `REPROIT_FAULT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Begin,
    Effect,
    End,
    Sink,
}

impl Fault {
    pub fn from_env_value(value: &str) -> Option<Fault> {
        match value {
            "begin" => Some(Fault::Begin),
            "effect" => Some(Fault::Effect),
            "end" => Some(Fault::End),
            "sink" => Some(Fault::Sink),
            _ => None,
        }
    }
}

pub struct RecordSettings {
    pub revision: Revision,
    pub runtime: String,
    pub sdk_version: String,
    pub redact_fields: Vec<JsonPath>,
    pub keep_env: Vec<String>,
    pub fault: Option<Fault>,
}

pub struct Recorder {
    settings: RecordSettings,
    redactor: Redactor,
    sampler: Mutex<Sampler>,
    state: Mutex<State>,
    uploader: Uploader,
    journal: Option<Journal>,
    captures: AtomicU64,
    dropped: AtomicU64,
    next_capture: AtomicU64,
}

#[derive(Default)]
struct State {
    open: HashMap<OperationId, Open>,
    startup: Option<Operation>,
    ring: VecDeque<(Operation, usize)>,
    ring_bytes: usize,
}

struct Open {
    name: String,
    parent: Option<OperationId>,
    input: Input,
    effects: Vec<Effect>,
    incomplete: Option<String>,
}

impl Recorder {
    /// The recorder the SDKs use: `reproit.toml` from `REPROIT_CONFIG` or the
    /// working directory (defaults when there is none), its sink, and the
    /// fault switch `REPROIT_FAULT`.
    pub fn from_environment(
        revision: &str,
        runtime: &str,
        sdk_version: &str,
    ) -> Result<Recorder, String> {
        let mut recorder = Recorder::configured(revision, runtime, sdk_version)?;
        let dir = journal::dir();
        let crashes: Vec<CrashCapture> = journal::scan(&dir, true)
            .into_iter()
            .filter(|(_, recovered)| !recovered.clean)
            .flat_map(|(_, recovered)| {
                journal::crash_captures(
                    recovered,
                    CrashSource::Crashed,
                    &CrashKind::Unknown,
                    None,
                    &[],
                )
            })
            .collect();
        recorder.submit_crashes(crashes);
        let meta = Meta {
            revision: revision.to_owned(),
            runtime: runtime.to_owned(),
            sdk_version: sdk_version.to_owned(),
            pid: std::process::id(),
            started_at_ms: now_ms(),
            memory_limit_bytes: Cgroup::of_self().and_then(|cgroup| cgroup.limit_bytes()),
        };
        match Journal::create(&dir, &meta) {
            Ok(journal) => recorder.journal = Some(journal),
            Err(error) => eprintln!("reproit: no crash journal in {}: {error}", dir.display()),
        }
        Ok(recorder)
    }

    /// The recorder the supervisor uses: it only makes crash captures from
    /// journals, which carry their own revision.
    pub fn for_crashes() -> Result<Recorder, String> {
        Recorder::configured("0000000", "", "")
    }

    fn configured(revision: &str, runtime: &str, sdk_version: &str) -> Result<Recorder, String> {
        let revision = Revision::try_from(revision.to_owned())?;
        let config_path = std::env::var("REPROIT_CONFIG")
            .map_or_else(|_| PathBuf::from(config::FILE_NAME), PathBuf::from);
        let config = if config_path.exists() {
            Some(Config::load(&config_path).map_err(|error| error.to_string())?)
        } else {
            None
        };
        let root = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let store = Store::open(config.as_ref().and_then(|c| c.sink.as_ref()), &root)
            .map_err(|error| error.to_string())?;
        let fault = std::env::var("REPROIT_FAULT")
            .ok()
            .and_then(|value| Fault::from_env_value(&value));
        let settings = RecordSettings {
            revision,
            runtime: runtime.to_owned(),
            sdk_version: sdk_version.to_owned(),
            redact_fields: config
                .as_ref()
                .map(|c| c.redact.fields.clone())
                .unwrap_or_default(),
            keep_env: config.map(|c| c.redact.keep_env).unwrap_or_default(),
            fault,
        };
        let uploader = Uploader::start(
            store,
            crate::journal::dir().join("spool"),
            fault == Some(Fault::Sink),
        );
        Ok(Recorder::new(settings, uploader))
    }

    pub fn new(settings: RecordSettings, uploader: Uploader) -> Recorder {
        let redactor = Redactor::new(settings.redact_fields.clone(), settings.keep_env.clone());
        Recorder {
            settings,
            redactor,
            sampler: Mutex::new(Sampler::default()),
            state: Mutex::new(State::default()),
            uploader,
            journal: None,
            captures: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            next_capture: AtomicU64::new(0),
        }
    }

    /// This process's crash journal, when it could be created.
    pub fn journal(&self) -> Option<&Journal> {
        self.journal.as_ref()
    }

    /// Writes a record when there is a journal. The record is made only then.
    fn journal_write(&self, record: impl FnOnce() -> JournalRecord) {
        if let Some(journal) = &self.journal {
            journal.write(&record());
        }
    }

    /// A fatal error the process sees before it ends: a panic that may abort,
    /// or an uncaught exception.
    pub fn fatal(&self, operation: Option<&OperationId>, error: &ErrorIdentity) {
        let (id, error) = (operation.cloned(), error.clone());
        self.journal_write(|| JournalRecord::Fatal { id, error });
    }

    /// The process ends cleanly: its journal holds no crash.
    pub fn mark_clean(&self) {
        if let Some(journal) = &self.journal {
            journal.mark_clean();
        }
    }

    /// Queues crash captures from a journal. Returns how many were queued.
    pub fn submit_crashes(&self, crashes: Vec<CrashCapture>) -> usize {
        crashes
            .into_iter()
            .filter_map(|crash| {
                let ring = crash
                    .earlier
                    .into_iter()
                    .map(|operation| (operation, 0))
                    .collect();
                let mut capture =
                    self.assemble(crash.startup, ring, crash.target, crash.incomplete)?;
                capture.revision = Revision::try_from(crash.meta.revision).ok()?;
                capture.runtime = crash.meta.runtime;
                capture.sdk_version = crash.meta.sdk_version;
                capture.crash = Some(crash.crash);
                self.submit(capture)
            })
            .count()
    }

    /// The mask the redactor gives a secret. The SDK uses it nowhere else.
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn begin(&self, id: OperationId, name: String, parent: Option<OperationId>, input: Input) {
        self.inject(Fault::Begin);
        let incomplete = match &input {
            Input::Http { body, .. } if body.is_digest_only() => {
                Some("inbound body above its limit".to_owned())
            }
            _ => None,
        };
        self.journal_write(|| JournalRecord::Begin {
            id: id.clone(),
            name: name.clone(),
            parent: parent.clone(),
            input: serde_json::to_value(&input).unwrap_or_default(),
        });
        if let Some(reason) = &incomplete {
            self.mark_incomplete(&id, reason);
        }
        let open = Open {
            name,
            parent,
            input,
            effects: Vec::new(),
            incomplete,
        };
        if let Ok(mut state) = self.state.lock() {
            state.open.insert(id, open);
        }
    }

    /// Records one finished call. The position in completion order is the
    /// effect's `seq`.
    pub fn effect(&self, operation: &OperationId, call: Call, result: Value) {
        self.inject(Fault::Effect);
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(open) = state.open.get_mut(operation) else {
            return;
        };
        if open.effects.len() >= EFFECTS_PER_OPERATION {
            open.incomplete = Some(format!("more than {EFFECTS_PER_OPERATION} effects"));
            return;
        }
        let seq = u32::try_from(open.effects.len()).unwrap_or(u32::MAX);
        self.journal_write(|| JournalRecord::Effect {
            id: operation.clone(),
            call: call.clone(),
            result: result.clone(),
        });
        open.effects.push(Effect::unkeyed(seq, call, result));
    }

    /// Finishes an operation. Returns the capture ID when it was captured.
    pub fn end(&self, id: &OperationId, outcome: Outcome) -> Option<CaptureId> {
        self.inject(Fault::End);
        self.journal_write(|| JournalRecord::End {
            id: id.clone(),
            status: outcome.status,
            error: outcome.error.clone(),
        });
        if id.as_str() == OperationId::STARTUP
            && let Some(journal) = &self.journal
        {
            journal.end_startup();
        }
        let (operation, incomplete) = {
            let mut state = self.state.lock().ok()?;
            let open = state.open.remove(id)?;
            let operation = Operation {
                id: id.clone(),
                name: open.name,
                parent: open.parent,
                input: open.input,
                effects: open.effects,
                outcome,
            };
            (operation, open.incomplete)
        };
        self.finish(operation, incomplete)
    }

    /// Keeps a finished operation in the ring buffer, and captures it when it
    /// fails or is sampled.
    fn finish(&self, operation: Operation, incomplete: Option<String>) -> Option<CaptureId> {
        let (target, snapshot) = {
            let mut state = self.state.lock().ok()?;
            if operation.kind() == OperationKind::Startup {
                state.startup = Some(operation);
                return None;
            }
            // A task runs inside its parent in replay, so it is never a target. A
            // failing task shows up as a failure of its parent or as a child.
            let wanted = operation.kind() != OperationKind::Task && self.wanted(&operation);
            if wanted {
                let snapshot = (state.startup.clone(), state.ring.clone());
                push_ring(&mut state, operation.clone());
                (operation, snapshot)
            } else {
                push_ring(&mut state, operation);
                return None;
            }
        };
        let (startup, ring) = snapshot;
        let capture = self.assemble(startup?, ring, target, incomplete)?;
        self.submit(capture)
    }

    /// Replaces the name and input of an open operation. A framework that knows
    /// the route and the request body only at the end of a request uses it.
    pub fn set_input(&self, operation: &OperationId, name: String, input: Input) {
        if let Ok(mut state) = self.state.lock()
            && let Some(open) = state.open.get_mut(operation)
        {
            if let Input::Http { body, .. } = &input
                && body.is_digest_only()
            {
                open.incomplete = Some("inbound body above its limit".to_owned());
                self.journal_write(|| JournalRecord::Incomplete {
                    id: operation.clone(),
                    reason: "inbound body above its limit".into(),
                });
            }
            self.journal_write(|| JournalRecord::Input {
                id: operation.clone(),
                name: name.clone(),
                input: serde_json::to_value(&input).unwrap_or_default(),
            });
            open.name = name;
            open.input = input;
        }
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

    /// The uploader, for the shutdown drain.
    pub fn uploader(&self) -> &Uploader {
        &self.uploader
    }

    fn inject(&self, fault: Fault) {
        assert!(
            self.settings.fault != Some(fault),
            "injected fault: {fault:?}"
        );
    }

    fn wanted(&self, operation: &Operation) -> bool {
        let outcome = &operation.outcome;
        self.wants(&operation.name, outcome.status, outcome.error.as_ref())
    }

    /// Whether a finished operation with this route, status, and failure is
    /// captured. It counts against the sampling budget, so ask once per
    /// operation. The Node.js SDK asks first and encodes only what is captured.
    pub fn wants(&self, name: &str, status: u16, error: Option<&ErrorIdentity>) -> bool {
        let Ok(mut sampler) = self.sampler.lock() else {
            return false;
        };
        let now = Instant::now();
        if status >= 500 || error.is_some() {
            let key = error.map_or_else(|| format!("{name}:{status}"), ErrorIdentity::key);
            sampler.allow_failure(&key, now)
        } else {
            sampler.allow_success(name, status, now)
        }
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
        let ring = earlier
            .into_iter()
            .map(|operation| (operation, 0))
            .collect();
        let capture = self.assemble(startup, ring, target, incomplete)?;
        self.submit(capture)
    }

    fn assemble(
        &self,
        startup: Operation,
        ring: VecDeque<(Operation, usize)>,
        target: Operation,
        incomplete: Option<String>,
    ) -> Option<Capture> {
        let earlier: Vec<Operation> = ring
            .into_iter()
            .map(|(operation, _)| operation)
            .filter(|operation| operation.id != target.id)
            .collect();
        let (tasks, prefix): (Vec<Operation>, Vec<Operation>) = earlier
            .into_iter()
            .partition(|operation| operation.kind() == OperationKind::Task);
        let mut known: HashSet<OperationId> = prefix.iter().map(|op| op.id.clone()).collect();
        known.insert(target.id.clone());
        known.insert(startup.id.clone());
        let mut children: Vec<Operation> = Vec::new();
        for task in tasks {
            if task
                .parent
                .as_ref()
                .is_some_and(|parent| known.contains(parent))
            {
                known.insert(task.id.clone());
                children.push(task);
            }
        }
        let skip = children.len().saturating_sub(CHILD_OPERATIONS);
        children.drain(..skip);
        let label = if target.outcome.is_failure() {
            Label::Failure
        } else {
            Label::Success
        };
        let replayability = match incomplete {
            Some(reason) => Replayability::Incomplete { reason },
            None => Replayability::Complete,
        };
        let request_id = request_id(&target.input);
        Some(Capture {
            id: self.capture_id(label)?,
            label,
            revision: self.settings.revision.clone(),
            runtime: self.settings.runtime.clone(),
            sdk_version: self.settings.sdk_version.clone(),
            request_id,
            captured_at_ms: now_ms(),
            replayability,
            startup,
            prefix,
            expected: target.outcome.clone(),
            target,
            children,
            ported: None,
            crash: None,
        })
    }

    fn submit(&self, capture: Capture) -> Option<CaptureId> {
        let mut capture = self.redactor.redact(capture);
        // Replay sends each recorded result in one frame.
        let oversized = capture
            .operations()
            .flat_map(|op| &op.effects)
            .find(|effect| to_canonical(effect).map_or(true, |text| text.len() > FRAME_BYTES / 2));
        if let Some(effect) = oversized
            && capture.replayability == Replayability::Complete
        {
            capture.replayability = Replayability::Incomplete {
                reason: format!("effect {} is above the replay frame limit", effect.seq),
            };
        }
        let Ok(bytes) = encode_capture(&capture) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let key = format!("captures/{}.json", capture.id);
        if self.uploader.submit(key, bytes) {
            self.captures.fetch_add(1, Ordering::Relaxed);
            Some(capture.id)
        } else {
            None
        }
    }

    fn capture_id(&self, label: Label) -> Option<CaptureId> {
        let tag = match label {
            Label::Failure => 'f',
            Label::Success => 's',
        };
        let mut random = [0_u8; 4];
        let _ = getrandom::fill(&mut random);
        let counter = self.next_capture.fetch_add(1, Ordering::Relaxed);
        let text = format!("{tag}-{}-{counter}{}", now_ms(), hex::encode(random));
        CaptureId::try_from(text).ok()
    }
}

fn push_ring(state: &mut State, operation: Operation) {
    let size = estimated_size(&operation);
    state.ring.push_back((operation, size));
    state.ring_bytes += size;
    while state.ring.len() > PREFIX_OPERATIONS || state.ring_bytes > PREFIX_BYTES {
        match state.ring.pop_front() {
            Some((_, removed)) => state.ring_bytes -= removed,
            None => break,
        }
    }
}

/// The encoded size of an operation, estimated without encoding it: record
/// mode runs this for every request, and the ring limit needs no precision.
fn estimated_size(operation: &Operation) -> usize {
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
    let effects: usize = operation
        .effects
        .iter()
        .map(|effect| 64 + call_size(&effect.call) + value_size(&effect.result))
        .sum();
    let outcome = headers_size(&operation.outcome.headers) + body_size(&operation.outcome.body);
    256 + operation.name.len() + input + effects + outcome
}

fn headers_size(headers: &[(String, String)]) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.len() + value.len() + 8)
        .sum()
}

fn call_size(call: &Call) -> usize {
    match call {
        Call::Http {
            url, headers, body, ..
        } => url.len() + headers_size(headers) + body_size(body),
        Call::Database { sql, params } => sql.len() + params.iter().map(value_size).sum::<usize>(),
        Call::Cache { command, args } => command.len() + args.iter().map(value_size).sum::<usize>(),
        _ => 64,
    }
}

fn body_size(body: &reproit_record::Body) -> usize {
    use reproit_record::Body;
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
        Value::Array(items) => items.iter().map(value_size).sum::<usize>() + 2,
        Value::Object(map) => {
            map.iter()
                .map(|(key, item)| key.len() + 4 + value_size(item))
                .sum::<usize>()
                + 2
        }
        _ => 8,
    }
}

fn request_id(input: &Input) -> Option<String> {
    let Input::Http { headers, .. } = input else {
        return None;
    };
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-request-id"))
        .map(|(_, value)| value.chars().take(128).collect())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, ErrorIdentity, decode_capture};
    use serde_json::json;

    use super::*;
    use crate::sink::Store;
    use crate::test_support::http_input;

    fn recorder(dir: &std::path::Path) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            redact_fields: vec![JsonPath::try_from("$.email".to_owned()).unwrap()],
            keep_env: Vec::new(),
            fault: None,
        };
        Recorder::new(
            settings,
            Uploader::start(Store::Local(dir.to_path_buf()), dir.join("spool"), false),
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
        let capture = decode_capture(&bytes).unwrap();
        assert_eq!(capture.label, Label::Failure);
        assert_eq!(capture.prefix.len(), 3);
        assert_eq!(capture.startup.id.as_str(), "startup");
        assert!(!String::from_utf8(bytes).unwrap().contains("a@b.io"));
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

    #[test]
    fn ring_holds_at_most_the_prefix_limit() {
        let mut state = State::default();
        for index in 0..PREFIX_OPERATIONS + 5 {
            let operation = Operation {
                id: id(&format!("h{index}")),
                name: "x".into(),
                parent: None,
                input: Input::Task {},
                effects: vec![],
                outcome: Outcome::new(200, vec![], Body::Empty, None),
            };
            push_ring(&mut state, operation);
        }
        assert_eq!(state.ring.len(), PREFIX_OPERATIONS);
        assert_eq!(state.ring.front().unwrap().0.id.as_str(), "h5");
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
}
