//! The engine for Node.js. `@reproit/sdk` calls these functions from
//! `src/engine.ts`. Values cross the boundary as JSON strings in the record
//! format, so the TypeScript side builds calls and outcomes and the engine
//! validates them.
//!
//! In record mode no function throws: an engine fault drops the capture, so
//! the app never sees it. In replay mode a missing recording throws an error
//! whose message starts with `diverged:`.

// The napi macros expand to unsafe FFI glue inside this crate.
#![allow(unsafe_code)]
// napi converts each JavaScript argument into an owned Rust value.
#![allow(clippy::needless_pass_by_value)]

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use napi::bindgen_prelude::{AsyncTask, Buffer, Object, ToNapiValue};
use napi::{Env, Error, Result, Task};
use napi_derive::napi;
use reproit_engine::bridge::{Address, Store};
use reproit_engine::buffer::{Recorder, required_failure};
use reproit_engine::deadline::{ENV_SEEDED_HELD, Held, Session};
use reproit_engine::redact::crypto_digest as engine_crypto_digest;
use reproit_engine::seed::{ENV_SEEDED_SERVED, Served};
use reproit_engine::serve::{
    ControlClient, ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayClient, ReplayError,
};
use reproit_record::limits::{
    BODY_BYTES, CAPTURE_WAIT, EFFECTS_PER_OPERATION, PREFIX_BYTES, PREFIX_OPERATIONS, UPLOAD_DRAIN,
};
use reproit_record::{Body, Call, Effect, ErrorIdentity, Operation, OperationId, Outcome, System};
use serde_json::{Value, json};

#[cfg(unix)]
pub mod fatal;
pub mod staging;

const SDK_NAME: &str = "reproit-node";

enum Runtime {
    Off,
    Record(Box<Recorder>),
    Replay(ReplayClient),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
/// The control channel, with one handle that waits for the next operation and
/// one that sends outcomes. Operations run at the same time (decision 94), so
/// an outcome must not wait for the next `run`.
static CONTROL: Mutex<Option<ControlClient>> = Mutex::new(None);
static OUTCOMES: Mutex<Option<ControlClient>> = Mutex::new(None);

fn failure(message: impl Into<String>) -> Error {
    Error::from_reason(message.into())
}

fn parse<T: serde::de::DeserializeOwned>(what: &str, json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|error| failure(format!("bad {what}: {error}")))
}

/// Runs record-mode engine code. A panic or an error is swallowed.
fn guarded(work: impl FnOnce() -> Result<()>) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(work));
}

/// The engine span clock, so the Node.js spans use its origin (decision 328).
#[napi]
#[allow(clippy::cast_precision_loss)]
pub fn elapsed_us() -> f64 {
    reproit_engine::buffer::elapsed_us() as f64
}

/// Chooses the mode from `REPROIT_MODE` once and returns it: `record`,
/// `replay`, or `off`. Replay that cannot reach the CLI throws.
#[napi]
pub fn init(revision: String, version: String) -> Result<String> {
    if RUNTIME.get().is_none() {
        let runtime = match std::env::var(ENV_MODE).as_deref() {
            Ok("off") => Runtime::Off,
            Ok("replay") => {
                let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
                let token = std::env::var(ENV_TOKEN).unwrap_or_default();
                let client = ReplayClient::connect(Path::new(&socket), &token, SDK_NAME, &version)
                    .map_err(|e| {
                        failure(format!(
                            "replay mode cannot reach the CLI at {socket:?}: {e}"
                        ))
                    })?;
                reproit_engine::memory::watch_replay_limit().map_err(failure)?;
                Runtime::Replay(client)
            }
            Ok("record") | Err(_) => {
                let runtime = format!(
                    "node {}",
                    std::env::var("REPROIT_NODE_VERSION").unwrap_or_default()
                );
                match Recorder::from_environment(&revision, &runtime, &version) {
                    Ok(recorder) => Runtime::Record(Box::new(recorder)),
                    Err(reason) => {
                        let line = format!("reproit: record mode is off: {reason}");
                        stay_off(&reason, &line)?
                    }
                }
            }
            Ok(other) => stay_off(
                &format!("REPROIT_MODE is {other:?}, not record, replay, or off"),
                &format!("reproit: unknown REPROIT_MODE {other:?}, using off"),
            )?,
        };
        let _ = RUNTIME.set(runtime);
        if let Some(recorder) = recorder() {
            guarded(|| {
                recorder.watch_disk();
                recorder.watch_memory(staging::drain_published);
                Ok(())
            });
        }
    }
    Ok(match RUNTIME.get() {
        Some(Runtime::Record(_)) => "record",
        Some(Runtime::Replay(_)) => "replay",
        _ => "off",
    }
    .into())
}

/// Record mode cannot run for `reason`. When `reproit.toml` asks for capture
/// it throws, and `register` ends the start (decision 256). Otherwise the
/// app runs with `line` in its log.
fn stay_off(reason: &str, line: &str) -> Result<Runtime> {
    if let Some(stop) = required_failure(reason) {
        return Err(failure(stop));
    }
    eprintln!("{line}");
    Ok(Runtime::Off)
}

fn recorder() -> Option<&'static Recorder> {
    match RUNTIME.get() {
        Some(Runtime::Record(recorder)) => Some(recorder),
        _ => None,
    }
}

fn operation_id(text: &str) -> Result<OperationId> {
    OperationId::try_from(text.to_owned()).map_err(failure)
}

/// A body as the SDK saw it: base64 bytes and the content type. The engine
/// encodes it, so the SDK does no JSON work per request.
#[derive(serde::Deserialize)]
struct RawBody {
    /// Base64 bytes, or null when the bytes come as a separate buffer.
    raw: Option<String>,
    content_type: Option<String>,
}

impl RawBody {
    fn body(&self) -> Result<Body> {
        self.body_or(&[])
    }

    /// The body from its base64 bytes, or from `separate` when it has none.
    fn body_or(&self, separate: &[u8]) -> Result<Body> {
        let decoded;
        let bytes = match &self.raw {
            Some(raw) => {
                decoded = STANDARD
                    .decode(raw)
                    .map_err(|e| failure(format!("bad body: {e}")))?;
                decoded.as_slice()
            }
            None => separate,
        };
        Ok(Body::capture(
            bytes,
            self.content_type.as_deref(),
            BODY_BYTES,
        ))
    }
}

#[derive(serde::Deserialize)]
struct RawOutcome {
    status: u16,
    headers: Vec<(String, String)>,
    body: RawBody,
    error: Option<ErrorIdentity>,
}

/// One finished operation as the SDK collected it. An HTTP input has a raw
/// body; effects are `{kind, call, result}`.
#[derive(serde::Deserialize)]
struct Finished {
    id: String,
    name: String,
    parent: Option<String>,
    input: Value,
    effects: Vec<Value>,
    outcome: RawOutcome,
    incomplete: Option<String>,
    /// When the operation ran (`Span`), from the SDK clock.
    #[serde(default)]
    span: Option<reproit_record::Span>,
}

fn operation_of(finished: Finished, request: &[u8], response: &[u8]) -> Result<Operation> {
    let mut input = finished.input;
    if let Some(raw) = input.pointer("/input/body").cloned()
        && raw.get("content_type").is_some()
    {
        let raw: RawBody = serde_json::from_value(raw).map_err(|e| failure(e.to_string()))?;
        input["input"]["body"] =
            serde_json::to_value(raw.body_or(request)?).map_err(|e| failure(e.to_string()))?;
    }
    let effects = finished
        .effects
        .into_iter()
        .enumerate()
        .map(|(seq, mut value)| {
            let result = value.get_mut("result").map_or(Value::Null, Value::take);
            let at_us = value.get_mut("at_us").and_then(|at| at.take().as_u64());
            if let Some(fields) = value.as_object_mut() {
                fields.remove("at_us");
            }
            let call: Call =
                serde_json::from_value(value).map_err(|e| failure(format!("bad call: {e}")))?;
            let seq = u32::try_from(seq).unwrap_or(u32::MAX);
            Ok(Effect::unkeyed(seq, call, result, at_us))
        })
        .collect::<Result<Vec<_>>>()?;
    let outcome = finished.outcome;
    Ok(Operation {
        id: operation_id(&finished.id)?,
        name: finished.name,
        parent: finished.parent.as_deref().map(operation_id).transpose()?,
        input: serde_json::from_value(input).map_err(|e| failure(format!("bad input: {e}")))?,
        effects,
        outcome: Outcome::undigested(
            outcome.status,
            outcome.headers,
            outcome.body.body_or(response)?,
            outcome.error,
        ),
        span: finished.span,
    })
}

/// Captures waiting for the recording thread. When full, a capture is
/// dropped: the app must never wait for the SDK.
const RECORD_QUEUE: usize = 4_096;

static RECORDING: OnceLock<SyncSender<String>> = OnceLock::new();
/// Captures sent to the recording thread and not yet handed to the uploader.
static RECORDING_PENDING: AtomicUsize = AtomicUsize::new(0);

/// Whether a finished operation is captured. It uses the sampling budget, so
/// the SDK asks once per operation and encodes only what is captured.
#[napi]
pub fn should_capture(
    name: String,
    status: u32,
    error_json: Option<String>,
    shapes: String,
) -> bool {
    let Some(recorder) = recorder() else {
        return false;
    };
    let error: Option<ErrorIdentity> = error_json.and_then(|json| serde_json::from_str(&json).ok());
    let status = u16::try_from(status).unwrap_or(u16::MAX);
    let mut wanted = false;
    guarded(|| {
        wanted = recorder.wants(&name, status, error.as_ref(), || shapes);
        Ok(())
    });
    wanted
}

/// Whether an inbound request records in full (`[record] sample`). `name` is
/// its method and path, without the query. The SDK asks once, before any
/// hook runs. Outside record mode every request records.
#[napi]
pub fn sample(name: String) -> bool {
    let Some(recorder) = recorder() else {
        return true;
    };
    let mut sampled = true;
    guarded(|| {
        sampled = recorder.sample(&name);
        Ok(())
    });
    sampled
}

/// Whether the failure of a request that was not sampled is captured, as
/// incomplete, within the rate limit. When it is, its route records every
/// request in full from now on, and the SDK sends the capture.
#[napi]
pub fn allow_unsampled(name: String, status: u32, error_json: Option<String>) -> bool {
    let Some(recorder) = recorder() else {
        return false;
    };
    let error: Option<ErrorIdentity> = error_json.and_then(|json| serde_json::from_str(&json).ok());
    let status = u16::try_from(status).unwrap_or(u16::MAX);
    let mut allowed = false;
    guarded(|| {
        allowed = recorder.allow_unsampled(&name, status, error.as_ref());
        Ok(())
    });
    allowed
}

#[derive(serde::Deserialize)]
struct Captured {
    startup: Finished,
    earlier: Vec<Finished>,
    target: Finished,
}

fn capture_of(json: &str) -> Result<()> {
    let Some(recorder) = recorder() else {
        return Ok(());
    };
    let captured: Captured = parse("capture", json)?;
    let incomplete = captured.target.incomplete.clone();
    let startup = operation_of(captured.startup, &[], &[])?;
    let earlier = captured
        .earlier
        .into_iter()
        .map(|finished| operation_of(finished, &[], &[]))
        .collect::<Result<Vec<_>>>()?;
    let target = operation_of(captured.target, &[], &[])?;
    recorder.capture((startup, earlier, target, incomplete));
    Ok(())
}

/// Captures one operation with the startup and the earlier operations the SDK
/// kept. Assembly, redaction, and upload run on a background thread, so the
/// event loop only sends the JSON.
#[napi]
pub fn record_capture(capture_json: String) {
    if recorder().is_none() {
        return;
    }
    let sender = RECORDING.get_or_init(|| {
        let (sender, receiver) = sync_channel::<String>(RECORD_QUEUE);
        let spawned = std::thread::Builder::new()
            .name("reproit-record".into())
            .spawn(move || {
                while let Ok(json) = receiver.recv() {
                    guarded(|| capture_of(&json));
                    RECORDING_PENDING.fetch_sub(1, Ordering::SeqCst);
                }
            });
        if spawned.is_err() {
            eprintln!("reproit: record mode cannot start its thread");
        }
        sender
    });
    RECORDING_PENDING.fetch_add(1, Ordering::SeqCst);
    if sender.try_send(capture_json).is_err() {
        RECORDING_PENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether an error-level log fails its operation: `[capture] error_logs`
/// from `reproit.toml`. Both modes read it, so replay counts the same
/// failures as record mode.
#[napi]
pub fn error_logs() -> bool {
    reproit_engine::buffer::capture_rules().error_logs
}

/// The limits that the SDK's ring of recent operations keeps, and the reason
/// that a capture of a request that was not sampled is incomplete, as JSON.
#[napi]
pub fn limits() -> String {
    json!({
        "prefix_operations": PREFIX_OPERATIONS,
        "prefix_bytes": PREFIX_BYTES,
        "effects_per_operation": EFFECTS_PER_OPERATION,
        "capture_wait_ms": u64::try_from(CAPTURE_WAIT.as_millis()).unwrap_or(u64::MAX),
        // Why the capture of a request that was not sampled is incomplete.
        "not_sampled": reproit_engine::sample::NOT_SAMPLED,
    })
    .to_string()
}

/// The recorded `{"position", "result"}` of a call, as JSON.
#[napi]
pub fn replay_effect(operation: String, seq: u32, call_json: String) -> Result<String> {
    let Some(Runtime::Replay(client)) = RUNTIME.get() else {
        return Err(failure("replay_effect outside replay mode"));
    };
    let call: Call = parse("call", &call_json)?;
    match client.effect(&operation_id(&operation)?, seq, &call) {
        Ok((position, result)) => Ok(json!({ "position": position, "result": result }).to_string()),
        Err(ReplayError::Diverged(reason)) => Err(failure(format!("diverged: {reason}"))),
        Err(ReplayError::Serve(error)) => Err(failure(format!("diverged: {error}"))),
    }
}

/// The text that names `call` in a `diverged` message, for example
/// `env PAYMENTS_URL`. One summary serves both SDKs and the CLI.
#[napi]
pub fn call_summary(call_json: String) -> Result<String> {
    let call: Call = parse("call", &call_json)?;
    Ok(call.summary())
}

/// The stand-in that seeded replay binds in place of a masked SQL
/// parameter, or null (`serve::seeded_stand_in`, decision 325).
#[napi]
pub fn seeded_stand_in(text: String) -> Option<String> {
    reproit_engine::serve::seeded_stand_in(&text)
}

/// True when seeded replay runs `call` live (`Call::runs_seeded`).
#[napi]
pub fn runs_seeded(call_json: String) -> Result<bool> {
    let call: Call = parse("call", &call_json)?;
    Ok(call.runs_seeded())
}

/// The deadlines of a session after `sql` ran on it, as JSON (decision 303).
/// `system` is `postgres` or `mysql`.
#[napi]
pub fn session_after(system: String, sql: String, session_json: String) -> Result<String> {
    let system: System = parse("system", &format!("{system:?}"))?;
    let mut session: Session = parse("session", &session_json)?;
    session.after(system, &sql);
    serde_json::to_string(&session).map_err(|e| failure(e.to_string()))
}

/// The first deadline of a session that ends `sql` when it waits, as the
/// JSON of `Expired`, or null.
#[napi]
pub fn session_deadline(
    system: String,
    sql: String,
    session_json: String,
) -> Result<Option<String>> {
    let system: System = parse("system", &format!("{system:?}"))?;
    let session: Session = parse("session", &session_json)?;
    let expired = session.deadline(system, &sql);
    expired
        .map(|e| serde_json::to_string(&e).map_err(|e| failure(e.to_string())))
        .transpose()
}

/// Seeded replay: true for a statement of the target with no end in the
/// recording. The SDK holds it until its deadline (decision 303).
#[napi]
pub fn holds_statement(operation: String, call_json: String) -> Result<bool> {
    static HELD: OnceLock<Option<Held>> = OnceLock::new();
    let held = HELD.get_or_init(|| {
        let text = std::env::var(ENV_SEEDED_HELD).ok()?;
        serde_json::from_str(&text).ok()
    });
    let Some(held) = held else {
        return Ok(false);
    };
    let call: Call = parse("call", &call_json)?;
    Ok(held.holds(&operation, &call))
}

/// Seeded replay: true for an answered read with a computed column. The SDK
/// takes its result from the capture, not from the seeded server (decision 314).
#[napi]
pub fn serves_answer(operation: String, call_json: String) -> Result<bool> {
    static SERVED: OnceLock<Option<Served>> = OnceLock::new();
    let served = SERVED.get_or_init(|| {
        let text = std::env::var(ENV_SEEDED_SERVED).ok()?;
        serde_json::from_str(&text).ok()
    });
    let Some(served) = served else {
        return Ok(false);
    };
    let call: Call = parse("call", &call_json)?;
    Ok(served.holds(&operation, &call))
}

/// Seeded replay: reports a database or cache call that ran live, with its
/// result in the record format. The CLI does not reply.
#[napi]
pub fn seeded(operation: String, seq: u32, call_json: String, result_json: String) -> Result<()> {
    let Some(Runtime::Replay(client)) = RUNTIME.get() else {
        return Err(failure("seeded outside replay mode"));
    };
    let call: Call = parse("call", &call_json)?;
    let result: Value = parse("result", &result_json)?;
    client
        .seeded(&operation_id(&operation)?, seq, &call, &result)
        .map_err(|e| failure(e.to_string()))
}

/// Seeded replay: the address of the bridge of `store` in this process,
/// started on first use (decision 338). A socket path on Linux and macOS,
/// `127.0.0.1:<port>` on Windows.
#[napi]
pub fn seeded_address(store: String, version: String) -> Result<String> {
    let store: Store = parse("store", &format!("{store:?}"))?;
    let address = reproit_engine::bridge::address(store, SDK_NAME, &version).map_err(failure)?;
    Ok(match address {
        #[cfg(unix)]
        Address::Unix(path) => path.to_string_lossy().into_owned(),
        #[cfg(windows)]
        Address::Tcp(at) => at.to_string(),
    })
}

/// The value that a promise of `waited` resolves with.
type Resolver<T> = Box<dyn FnOnce(Env) -> Result<T>>;

/// Runs `wait` on a new thread and gives a promise of its result. A replay
/// wait blocks until another operation goes on. On a thread of the libuv
/// pool (four by default, and the wait for the next operation holds one),
/// three waiting operations took every thread. The operation they waited
/// for then could not ask for its turn, so each wait stalled (trial 9).
fn waited<'env, T, F>(env: &'env Env, name: &str, wait: F) -> Result<Object<'env>>
where
    T: ToNapiValue + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let (deferred, promise) = env.create_deferred::<T, Resolver<T>>()?;
    let thread = std::thread::Builder::new().name(name.into());
    let spawned = thread.spawn(move || match wait() {
        Ok(value) => deferred.resolve(Box::new(move |_| Ok(value))),
        Err(error) => deferred.reject(error),
    });
    spawned.map_err(|e| failure(format!("cannot start the {name} thread: {e}")))?;
    Ok(promise)
}

/// Seeded replay: resolves when the next database or cache call of the
/// operation may run, in the recorded order (decision 104). Each operation
/// waits for one turn at a time, so there are at most as many threads as
/// operations that run at the same time.
#[napi(ts_return_type = "Promise<void>")]
pub fn seeded_turn(env: &Env, operation: String) -> Result<Object<'_>> {
    let id = operation_id(&operation)?;
    waited(env, "reproit-seeded-turn", move || {
        let Some(Runtime::Replay(client)) = RUNTIME.get() else {
            return Err(failure("turn outside replay mode"));
        };
        client.turn(&id).map_err(|e| failure(e.to_string()))
    })
}

/// Opens the control channel. Replay calls it once startup is done.
#[napi]
pub fn connect_control(version: String) -> Result<()> {
    let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
    let token = std::env::var(ENV_TOKEN).unwrap_or_default();
    let client = ControlClient::connect(Path::new(&socket), &token, SDK_NAME, &version)
        .map_err(|e| failure(e.to_string()))?;
    let outcomes = client.try_clone().map_err(|e| failure(e.to_string()))?;
    *OUTCOMES.lock().map_err(|_| failure("control lock"))? = Some(outcomes);
    *CONTROL.lock().map_err(|_| failure("control lock"))? = Some(client);
    Ok(())
}

/// The next recorded operation to run, as JSON, or null when the CLI is done.
/// It waits on its own thread for the whole replay, so it keeps no thread of
/// the libuv pool.
#[napi(ts_return_type = "Promise<string | null>")]
pub fn next_operation(env: &Env) -> Result<Object<'_>> {
    waited(env, "reproit-next-operation", || {
        let mut guard = CONTROL.lock().map_err(|_| failure("control lock"))?;
        let control = guard
            .as_mut()
            .ok_or_else(|| failure("control channel is not open"))?;
        let next = control
            .next_operation()
            .map_err(|e| failure(e.to_string()))?;
        next.map(|operation| serde_json::to_string(&operation).map_err(|e| failure(e.to_string())))
            .transpose()
    })
}

/// Replay: ends the control channel when the app exits. The worker thread
/// that waits for the next operation then returns, and Node.js, which waits
/// for its worker threads at exit, can end.
#[napi]
pub fn close_control() {
    if let Ok(Some(control)) = OUTCOMES.lock().as_deref() {
        control.close();
    }
}

#[napi]
pub fn send_outcome(operation: String, outcome_json: String, handled: bool) -> Result<()> {
    let raw: RawOutcome = parse("outcome", &outcome_json)?;
    let outcome = Outcome::new(raw.status, raw.headers, raw.body.body()?, raw.error);
    let mut guard = OUTCOMES.lock().map_err(|_| failure("control lock"))?;
    let control = guard
        .as_mut()
        .ok_or_else(|| failure("control channel is not open"))?;
    control
        .send_outcome(operation_id(&operation)?, outcome, handled)
        .map_err(|e| failure(e.to_string()))
}

/// A body in the record format, as JSON.
#[napi]
pub fn capture_body(bytes: Buffer, content_type: Option<String>) -> String {
    let body = Body::capture(&bytes, content_type.as_deref(), BODY_BYTES);
    serde_json::to_string(&body).unwrap_or_else(|_| "{\"encoding\":\"empty\"}".into())
}

/// The bytes of a stored body, or null when only its digest is stored.
#[napi]
pub fn body_bytes(body_json: String) -> Result<Option<Buffer>> {
    let body: Body = parse("body", &body_json)?;
    Ok(body.to_bytes().map(Buffer::from))
}

/// The digest of a secret crypto input or key. A mask is its own digest.
#[napi]
pub fn crypto_digest(bytes: Buffer) -> String {
    engine_crypto_digest(&bytes)
}

/// The input digest of a crypto call over JSON (JWT claims), after
/// redaction (`Redactor::crypto_json_digest`).
#[napi]
pub fn crypto_json_digest(json: String) -> String {
    let redactor =
        recorder().map_or_else(reproit_engine::buffer::rules_redactor, Recorder::redactor);
    redactor.crypto_json_digest(&json)
}

/// Whether the log hooks mask the app's own log lines: `[redact] app_logs`
/// (decision 257).
#[napi]
pub fn masks_app_logs() -> bool {
    reproit_engine::buffer::rules_redactor().masks_app_logs()
}

/// One line of the app's own log with personal data and secrets masked, or
/// null when it needs no change (`Redactor::mask_log`). The masks are those
/// of the captures. A fault writes the line as it is.
#[napi]
pub fn mask_log(line: String) -> Option<String> {
    let redactor =
        recorder().map_or_else(reproit_engine::buffer::rules_redactor, Recorder::redactor);
    std::panic::catch_unwind(AssertUnwindSafe(|| redactor.mask_log(&line))).unwrap_or(None)
}

/// Record-mode counters, for tests and diagnostics.
#[napi]
pub fn stats() -> String {
    match recorder() {
        Some(recorder) => json!({
            "captures": recorder.captures(),
            "uploaded": recorder.uploader().uploaded(),
            "dropped": recorder.dropped(),
            "spooled": recorder.uploader().spooled(),
        })
        .to_string(),
        None => "{}".into(),
    }
}

/// Whether this process makes captures now (decision 242). It never panics.
#[napi]
pub fn capturing() -> bool {
    let capturing = || recorder().is_some_and(Recorder::capturing);
    std::panic::catch_unwind(capturing).unwrap_or(false)
}

/// True when the crash journal exists. When the engine makes the journal
/// later (a full disk at start), the SDK asks again.
#[napi]
pub fn journal_ready() -> bool {
    recorder().and_then(Recorder::journal).is_some()
}

/// How a journal record is written: with no redaction (`0`, a record with no
/// text that a rule masks), redacted when the scan finds a hit (`1`), or
/// always parsed and redacted (`2`, a record that can hold a secret that no
/// scan knows yet).
const RECORD_PLAIN: u32 = 0;
const RECORD_FORCED: u32 = 2;

/// Redacts, seals, and appends one journal record that does not fit in the
/// staging buffer (decision 232), after the queued records.
#[napi]
pub fn journal_record(json: String, how: u32) {
    staging::write_now(json.as_bytes(), how);
}

/// Redacts, seals, and appends one journal record, in its `How`.
fn write_record(json: &[u8], how: u32) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        match how {
            RECORD_PLAIN => {
                if let Some(journal) = recorder.journal() {
                    journal.write_json(json);
                }
            }
            _ => recorder.journal_json(json, how == RECORD_FORCED),
        }
        Ok(())
    });
}

/// The startup operation ended: later records go to the ring.
#[napi]
pub fn journal_end_startup() {
    staging::drain_published();
    if let Some(journal) = recorder().and_then(Recorder::journal) {
        journal.end_startup();
    }
}

/// The process exits with code 0: writes the queued captures to the spool
/// with no network, marks the journal clean, and deletes it when `keep` is
/// false (no unfinished operation or fatal error) and the spool is empty.
#[napi]
pub fn finish_clean(keep: bool) {
    if let Some(recorder) = recorder() {
        guarded(|| {
            staging::drain_published();
            recorder.uploader().drain(Duration::ZERO);
            recorder.finish_clean(keep);
            Ok(())
        });
    }
}

pub struct Drain;

impl Task for Drain {
    type Output = u32;
    type JsValue = u32;

    /// Waits on a worker thread, so the event loop keeps running.
    fn compute(&mut self) -> Result<u32> {
        let Some(recorder) = recorder() else {
            return Ok(0);
        };
        let deadline = Instant::now() + UPLOAD_DRAIN;
        // Captures still on the recording thread reach the uploader first.
        while RECORDING_PENDING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut spooled = 0;
        guarded(|| {
            let left = deadline.saturating_duration_since(Instant::now());
            spooled = recorder.uploader().drain(left);
            Ok(())
        });
        // The journal records of the queue go before the clean mark.
        guarded(|| {
            staging::drain_published();
            Ok(())
        });
        // A shutdown by SIGTERM is not a crash.
        recorder.mark_clean();
        Ok(u32::try_from(spooled).unwrap_or(u32::MAX))
    }

    fn resolve(&mut self, _env: Env, output: u32) -> Result<u32> {
        Ok(output)
    }
}

/// Shutdown: uploads the queued captures for at most 5 seconds, then writes
/// the rest to the spool. Resolves to the number of captures spooled.
#[napi]
pub fn drain() -> AsyncTask<Drain> {
    AsyncTask::new(Drain)
}

/// The process exits now: writes the queued captures to the spool, with no
/// network.
#[napi]
pub fn spool_queued() {
    if let Some(recorder) = recorder() {
        guarded(|| {
            recorder.uploader().drain(Duration::ZERO);
            Ok(())
        });
    }
}
