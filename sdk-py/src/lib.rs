//! The engine for Python. The `reproit` package calls these functions as
//! `reproit._engine`. Calls, results, inputs, and errors cross the boundary as
//! JSON strings in the record format, so the Python side builds them and the
//! engine validates them. The engine keeps the open operations, the ring of
//! earlier operations, the journal, redaction, sampling, sealing, and the
//! sink, as it does for the Rust SDK.
//!
//! Flow: `init` chooses the mode and opens the startup operation. In record
//! mode `record` turns operations and effects into journal records and
//! captures. In replay mode `replay` asks the CLI for each recorded result
//! and runs the operations that the CLI sends.
//!
//! In record mode no function raises: an engine fault drops the capture, so
//! the app never sees it. In replay mode a call with no recording raises
//! `Diverged`.

// The PyO3 macros expand to unsafe FFI glue inside this crate, and `clock`
// swaps two C method entries.
#![allow(unsafe_code)]

mod clock;
mod record;
mod replay;

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::OnceLock;

use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::prelude::*;
use reproit_engine::buffer::{Recorder, required_failure};
use reproit_engine::serve::{ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayClient};
use reproit_record::{Input, OperationId};

const SDK_NAME: &str = "reproit-python";

create_exception!(_engine, Diverged, PyException);

enum Runtime {
    Off,
    Record(Box<Recorder>),
    Replay(ReplayClient),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

pub(crate) fn failure(message: impl Into<String>) -> PyErr {
    PyRuntimeError::new_err(message.into())
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(what: &str, json: &str) -> PyResult<T> {
    serde_json::from_str(json).map_err(|error| failure(format!("bad {what}: {error}")))
}

pub(crate) fn operation_id(text: &str) -> PyResult<OperationId> {
    OperationId::try_from(text.to_owned()).map_err(failure)
}

/// Runs record-mode engine code. A panic or an error is swallowed, so an
/// SDK fault never reaches the app (fail open).
pub(crate) fn guarded<T>(work: impl FnOnce() -> PyResult<T>) -> Option<T> {
    std::panic::catch_unwind(AssertUnwindSafe(work))
        .ok()
        .and_then(Result::ok)
}

pub(crate) fn recorder() -> Option<&'static Recorder> {
    match RUNTIME.get() {
        Some(Runtime::Record(recorder)) => Some(recorder),
        _ => None,
    }
}

pub(crate) fn client() -> PyResult<&'static ReplayClient> {
    match RUNTIME.get() {
        Some(Runtime::Replay(client)) => Ok(client),
        _ => Err(failure("not in replay mode")),
    }
}

/// Chooses the mode from `REPROIT_MODE` once and returns it: `record`,
/// `replay`, or `off`. `runtime` names the interpreter, as `python 3.12.3`.
/// Replay that cannot reach the CLI raises, and so does a record mode that
/// cannot run when `reproit.toml` asks for capture (decision 256).
#[pyfunction]
fn init(revision: &str, version: &str, runtime: &str) -> PyResult<&'static str> {
    if RUNTIME.get().is_none() {
        let mode = choose(revision, version, runtime)?;
        let _ = RUNTIME.set(mode);
        if let Some(recorder) = recorder() {
            guarded(|| {
                recorder.watch_disk();
                recorder.watch_captures();
                // Each record is written at once, so a pressure report has
                // nothing to write first.
                recorder.watch_memory(|| {});
                let startup = OperationId::startup();
                recorder.begin(startup, "startup".into(), None, Input::Startup {});
                Ok(())
            });
        }
    }
    Ok(mode())
}

fn choose(revision: &str, version: &str, runtime: &str) -> PyResult<Runtime> {
    Ok(match std::env::var(ENV_MODE).as_deref() {
        Ok("off") => Runtime::Off,
        Ok("replay") => {
            let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
            let token = std::env::var(ENV_TOKEN).unwrap_or_default();
            let client = ReplayClient::connect(Path::new(&socket), &token, SDK_NAME, version)
                .map_err(|e| {
                    failure(format!(
                        "replay mode cannot reach the CLI at {socket:?}: {e}"
                    ))
                })?;
            reproit_engine::memory::watch_replay_limit().map_err(failure)?;
            Runtime::Replay(client)
        }
        Ok("record") | Err(_) => match Recorder::from_environment(revision, runtime, version) {
            Ok(recorder) => Runtime::Record(Box::new(recorder)),
            Err(reason) => stay_off(&reason, &format!("reproit: record mode is off: {reason}"))?,
        },
        Ok(other) => stay_off(
            &format!("REPROIT_MODE is {other:?}, not record, replay, or off"),
            &format!("reproit: unknown REPROIT_MODE {other:?}, using off"),
        )?,
    })
}

/// Record mode cannot run for `reason`. When `reproit.toml` asks for capture
/// it raises, and the SDK ends the start with code 78. Otherwise the app runs
/// with `line` in its log.
fn stay_off(reason: &str, line: &str) -> PyResult<Runtime> {
    if let Some(stop) = required_failure(reason) {
        return Err(failure(stop));
    }
    eprintln!("{line}");
    Ok(Runtime::Off)
}

/// The mode that `init` chose: `record`, `replay`, or `off`.
#[pyfunction]
fn mode() -> &'static str {
    match RUNTIME.get() {
        Some(Runtime::Record(_)) => "record",
        Some(Runtime::Replay(_)) => "replay",
        _ => "off",
    }
}

/// The engine span clock in microseconds, so spans and journal times share
/// one origin (decision 328).
#[pyfunction]
fn elapsed_us() -> u64 {
    reproit_engine::buffer::elapsed_us()
}

/// Whether an error-level log fails its operation: `[capture] error_logs`.
/// Both modes read it, so replay counts the same failures as record mode.
#[pyfunction]
fn error_logs() -> bool {
    reproit_engine::buffer::capture_rules().error_logs
}

/// Whether the log hook masks the app's own log lines: `[redact] app_logs`
/// (decision 257).
#[pyfunction]
fn masks_app_logs() -> bool {
    reproit_engine::buffer::rules_redactor().masks_app_logs()
}

/// One line of the app's own log with personal data and secrets masked, or
/// `None` when it needs no change. A fault writes the line as it is.
#[pyfunction]
fn mask_log(line: &str) -> Option<String> {
    let redactor =
        recorder().map_or_else(reproit_engine::buffer::rules_redactor, Recorder::redactor);
    std::panic::catch_unwind(AssertUnwindSafe(|| redactor.mask_log(line))).unwrap_or(None)
}

/// The text that names a call in a `diverged` message, for example
/// `env PAYMENTS_URL`.
#[pyfunction]
fn call_summary(call_json: &str) -> PyResult<String> {
    let call: reproit_record::Call = parse("call", call_json)?;
    Ok(call.summary())
}

#[pymodule]
#[pyo3(name = "_engine")]
fn engine(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("Diverged", module.py().get_type::<Diverged>())?;
    module.add("SDK_NAME", SDK_NAME)?;
    module.add_function(wrap_pyfunction!(init, module)?)?;
    module.add_function(wrap_pyfunction!(mode, module)?)?;
    module.add_function(wrap_pyfunction!(elapsed_us, module)?)?;
    module.add_function(wrap_pyfunction!(error_logs, module)?)?;
    module.add_function(wrap_pyfunction!(masks_app_logs, module)?)?;
    module.add_function(wrap_pyfunction!(mask_log, module)?)?;
    module.add_function(wrap_pyfunction!(call_summary, module)?)?;
    clock::register(module)?;
    record::register(module)?;
    replay::register(module)
}
