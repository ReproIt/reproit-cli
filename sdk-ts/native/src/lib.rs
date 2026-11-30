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
use std::sync::{Mutex, OnceLock};

use napi::bindgen_prelude::{AsyncTask, Buffer};
use napi::{Env, Error, Result, Task};
use napi_derive::napi;
use reproit_engine::buffer::Recorder;
use reproit_engine::redact::crypto_digest as engine_crypto_digest;
use reproit_engine::serve::{
    ControlClient, ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayClient, ReplayError,
};
use reproit_record::limits::BODY_BYTES;
use reproit_record::{Body, Call, ErrorIdentity, Input, OperationId, Outcome};
use serde_json::{Value, json};

const SDK_NAME: &str = "reproit-node";

enum Runtime {
    Off,
    Record(Box<Recorder>),
    Replay(ReplayClient),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static CONTROL: Mutex<Option<ControlClient>> = Mutex::new(None);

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
                        eprintln!("reproit: record mode is off: {reason}");
                        Runtime::Off
                    }
                }
            }
            Ok(other) => {
                eprintln!("reproit: unknown REPROIT_MODE {other:?}, using off");
                Runtime::Off
            }
        };
        let _ = RUNTIME.set(runtime);
    }
    Ok(match RUNTIME.get() {
        Some(Runtime::Record(_)) => "record",
        Some(Runtime::Replay(_)) => "replay",
        _ => "off",
    }
    .into())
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

#[napi]
pub fn begin(operation: String, name: String, parent: Option<String>, input_json: String) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        let id = operation_id(&operation)?;
        let parent = parent.as_deref().map(operation_id).transpose()?;
        let input: Input = parse("input", &input_json)?;
        recorder.begin(id, name, parent, input);
        Ok(())
    });
}

#[napi]
pub fn effect(operation: String, call_json: String, result_json: String) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        let call: Call = parse("call", &call_json)?;
        let result: Value = parse("result", &result_json)?;
        recorder.effect(&operation_id(&operation)?, call, result);
        Ok(())
    });
}

#[napi]
pub fn end(operation: String, outcome_json: String) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        let outcome: Outcome = parse("outcome", &outcome_json)?;
        recorder.end(&operation_id(&operation)?, outcome);
        Ok(())
    });
}

#[napi]
pub fn set_input(operation: String, name: String, input_json: String) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        let input: Input = parse("input", &input_json)?;
        recorder.set_input(&operation_id(&operation)?, name, input);
        Ok(())
    });
}

#[napi]
pub fn mark_incomplete(operation: String, reason: String) {
    let Some(recorder) = recorder() else { return };
    guarded(|| {
        recorder.mark_incomplete(&operation_id(&operation)?, &reason);
        Ok(())
    });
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

/// Opens the control channel. Replay calls it once startup is done.
#[napi]
pub fn connect_control(version: String) -> Result<()> {
    let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
    let token = std::env::var(ENV_TOKEN).unwrap_or_default();
    let client = ControlClient::connect(Path::new(&socket), &token, SDK_NAME, &version)
        .map_err(|e| failure(e.to_string()))?;
    *CONTROL.lock().map_err(|_| failure("control lock"))? = Some(client);
    Ok(())
}

pub struct NextOperation;

impl Task for NextOperation {
    type Output = Option<String>;
    type JsValue = Option<String>;

    /// Waits on a worker thread, so the event loop keeps running.
    fn compute(&mut self) -> Result<Option<String>> {
        let mut guard = CONTROL.lock().map_err(|_| failure("control lock"))?;
        let control = guard
            .as_mut()
            .ok_or_else(|| failure("control channel is not open"))?;
        let next = control
            .next_operation()
            .map_err(|e| failure(e.to_string()))?;
        next.map(|operation| serde_json::to_string(&operation).map_err(|e| failure(e.to_string())))
            .transpose()
    }

    fn resolve(&mut self, _env: Env, output: Option<String>) -> Result<Option<String>> {
        Ok(output)
    }
}

/// The next recorded operation to run, as JSON, or null when the CLI is done.
#[napi]
pub fn next_operation() -> AsyncTask<NextOperation> {
    AsyncTask::new(NextOperation)
}

#[napi]
pub fn send_outcome(operation: String, outcome_json: String, handled: bool) -> Result<()> {
    let outcome: Outcome = parse("outcome", &outcome_json)?;
    let mut guard = CONTROL.lock().map_err(|_| failure("control lock"))?;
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

/// An outcome with its body digest and sorted lowercase headers, as JSON.
#[napi]
pub fn make_outcome(
    status: u32,
    headers_json: String,
    body_json: String,
    error_json: Option<String>,
) -> Result<String> {
    let headers: Vec<(String, String)> = parse("headers", &headers_json)?;
    let body: Body = parse("body", &body_json)?;
    let error: Option<ErrorIdentity> = error_json.map(|json| parse("error", &json)).transpose()?;
    let status = u16::try_from(status).map_err(|_| failure("status is out of range"))?;
    serde_json::to_string(&Outcome::new(status, headers, body, error))
        .map_err(|e| failure(e.to_string()))
}

/// The digest of a secret crypto input or key. A mask is its own digest.
#[napi]
pub fn crypto_digest(bytes: Buffer) -> String {
    engine_crypto_digest(&bytes)
}

/// Record-mode counters, for tests and diagnostics.
#[napi]
pub fn stats() -> String {
    match recorder() {
        Some(recorder) => json!({
            "captures": recorder.captures(),
            "uploaded": recorder.uploaded(),
            "dropped": recorder.dropped(),
        })
        .to_string(),
        None => "{}".into(),
    }
}
