//! Replay mode: the effects channel and the control channel of the CLI, and
//! the parts of seeded replay that a driver adapter needs. A call that waits
//! on the CLI releases the interpreter lock, so other threads run.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use pyo3::prelude::*;
use reproit_engine::bridge::{Address, Store};
use reproit_engine::deadline::{ENV_SEEDED_HELD, Held, Session};
use reproit_engine::seed::{ENV_SEEDED_SERVED, Served};
use reproit_engine::serve::{ControlClient, ENV_SOCKET, ENV_TOKEN, ReplayError};
use reproit_record::limits::BODY_BYTES;
use reproit_record::{Body, Call, Outcome, System};
use serde_json::{Value, json};

use crate::{Diverged, SDK_NAME, client, failure, operation_id, parse};

/// The control channel: one handle waits for the next operation, and one
/// sends outcomes, because operations run at the same time (decision 94).
static CONTROL: Mutex<Option<ControlClient>> = Mutex::new(None);
static OUTCOMES: Mutex<Option<ControlClient>> = Mutex::new(None);

fn diverged(reason: impl Into<String>) -> PyErr {
    Diverged::new_err(reason.into())
}

/// The recorded position and result of a call, as `(position, result_json)`.
/// The result is `{"ok": ...}`, `{"error": ...}`, or `{"pending": true}` for
/// a call with no end at a crash. A call with no recording raises `Diverged`.
#[pyfunction]
fn replay_effect(py: Python<'_>, id: &str, seq: u32, call_json: &str) -> PyResult<(u32, String)> {
    let client = client()?;
    let (id, call): (_, Call) = (operation_id(id)?, parse("call", call_json)?);
    let answer = py.detach(|| client.effect(&id, seq, &call));
    match answer {
        Ok((position, result)) => Ok((position, result.to_string())),
        Err(ReplayError::Diverged(reason)) => Err(diverged(reason)),
        Err(ReplayError::Serve(error)) => Err(diverged(error.to_string())),
    }
}

/// Opens the control channel. Replay calls it once startup is done.
#[pyfunction]
fn connect_control(version: &str) -> PyResult<()> {
    let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
    let token = std::env::var(ENV_TOKEN).unwrap_or_default();
    let control = ControlClient::connect(Path::new(&socket), &token, SDK_NAME, version)
        .map_err(|e| failure(e.to_string()))?;
    let outcomes = control.try_clone().map_err(|e| failure(e.to_string()))?;
    *OUTCOMES.lock().map_err(|_| failure("control lock"))? = Some(outcomes);
    *CONTROL.lock().map_err(|_| failure("control lock"))? = Some(control);
    Ok(())
}

/// The next recorded operation to run, as JSON, or `None` when the CLI is
/// done. It blocks without the interpreter lock.
#[pyfunction]
fn next_operation(py: Python<'_>) -> PyResult<Option<String>> {
    py.detach(|| {
        let mut guard = CONTROL.lock().map_err(|_| failure("control lock"))?;
        let control = guard
            .as_mut()
            .ok_or_else(|| failure("the control channel is not open"))?;
        let next = control
            .next_operation()
            .map_err(|e| failure(e.to_string()))?;
        Ok(next.map(|operation| json!(operation).to_string()))
    })
}

/// Sends the outcome of a replayed operation.
#[pyfunction]
#[pyo3(signature = (id, status, headers, body, content_type, error_json, handled))]
fn send_outcome(
    id: &str,
    status: u16,
    headers: Vec<(String, String)>,
    body: &[u8],
    content_type: Option<&str>,
    error_json: Option<&str>,
    handled: bool,
) -> PyResult<()> {
    let error = error_json.map(|json| parse("error", json)).transpose()?;
    let body = Body::capture(body, content_type, BODY_BYTES);
    let outcome = Outcome::new(status, headers, body, error);
    let mut guard = OUTCOMES.lock().map_err(|_| failure("control lock"))?;
    let control = guard
        .as_mut()
        .ok_or_else(|| failure("the control channel is not open"))?;
    control
        .send_outcome(operation_id(id)?, outcome, handled)
        .map_err(|e| failure(e.to_string()))
}

/// Ends the control channel at exit, so a thread that waits for the next
/// operation returns.
#[pyfunction]
fn close_control() {
    if let Ok(Some(control)) = OUTCOMES.lock().as_deref() {
        control.close();
    }
}

/// Seeded replay: blocks until the next database or cache call of the
/// operation may run, in the recorded order (decision 104).
#[pyfunction]
fn seeded_turn(py: Python<'_>, id: &str) -> PyResult<()> {
    let (client, id) = (client()?, operation_id(id)?);
    let turn = py.detach(|| client.turn(&id));
    turn.map_err(|e| diverged(format!("no seeded turn: {e}")))
}

/// Seeded replay: reports a call that ran live, with its result in the
/// record format. The CLI does not reply.
#[pyfunction]
fn seeded(id: &str, seq: u32, call_json: &str, result_json: &str) -> PyResult<()> {
    let call: Call = parse("call", call_json)?;
    let result: Value = parse("result", result_json)?;
    let reported = client()?.seeded(&operation_id(id)?, seq, &call, &result);
    reported.map_err(|e| diverged(format!("{}: seeded call not reported: {e}", call.summary())))
}

/// True when seeded replay runs the call live (`Call::runs_seeded`).
#[pyfunction]
fn runs_seeded(call_json: &str) -> PyResult<bool> {
    Ok(parse::<Call>("call", call_json)?.runs_seeded())
}

/// True for a database or cache call that waits for its turn in seeded
/// replay: any statement but a connect.
#[pyfunction]
fn is_ordered(call_json: &str) -> PyResult<bool> {
    let call: Call = parse("call", call_json)?;
    Ok(reproit_engine::serve::is_ordered_state_call(&call))
}

/// Seeded replay: true for a statement of the target with no end in the
/// recording. The SDK holds it until its deadline (decision 303).
#[pyfunction]
fn holds_statement(id: &str, call_json: &str) -> PyResult<bool> {
    static HELD: OnceLock<Option<Held>> = OnceLock::new();
    let held =
        HELD.get_or_init(|| serde_json::from_str(&std::env::var(ENV_SEEDED_HELD).ok()?).ok());
    let Some(held) = held else { return Ok(false) };
    Ok(held.holds(id, &parse("call", call_json)?))
}

/// Seeded replay: true for an answered read with a computed column. Its
/// result comes from the capture, not from the seeded server (decision 314).
#[pyfunction]
fn serves_answer(id: &str, call_json: &str) -> PyResult<bool> {
    static SERVED: OnceLock<Option<Served>> = OnceLock::new();
    let served =
        SERVED.get_or_init(|| serde_json::from_str(&std::env::var(ENV_SEEDED_SERVED).ok()?).ok());
    let Some(served) = served else {
        return Ok(false);
    };
    Ok(served.holds(id, &parse("call", call_json)?))
}

/// Seeded replay: the address of the bridge of `store` in this process,
/// started on first use (decision 338). A socket path on Linux and macOS,
/// `127.0.0.1:<port>` on Windows.
#[pyfunction]
fn seeded_address(store: &str, version: &str) -> PyResult<String> {
    let store: Store = parse("store", &json!(store).to_string())?;
    let address = reproit_engine::bridge::address(store, SDK_NAME, version).map_err(failure)?;
    Ok(match address {
        #[cfg(unix)]
        Address::Unix(path) => path.to_string_lossy().into_owned(),
        #[cfg(windows)]
        Address::Tcp(at) => at.to_string(),
    })
}

/// The stand-in that seeded replay binds in place of a masked SQL
/// parameter, or `None` (decision 325).
#[pyfunction]
fn seeded_stand_in(text: &str) -> Option<String> {
    reproit_engine::serve::seeded_stand_in(text)
}

/// The deadlines of a session after `sql` ran on it, as JSON (decision 303).
/// `system` is `postgres` or `mysql`.
#[pyfunction]
fn session_after(system: &str, sql: &str, session_json: &str) -> PyResult<String> {
    let system: System = parse("system", &json!(system).to_string())?;
    let mut session: Session = parse("session", session_json)?;
    session.after(system, sql);
    serde_json::to_string(&session).map_err(|e| failure(e.to_string()))
}

/// The first deadline of a session that ends `sql` when it waits, as JSON,
/// or `None`.
#[pyfunction]
fn session_deadline(system: &str, sql: &str, session_json: &str) -> PyResult<Option<String>> {
    let system: System = parse("system", &json!(system).to_string())?;
    let session: Session = parse("session", session_json)?;
    let expired = session.deadline(system, sql);
    let text = expired.map(|e| serde_json::to_string(&e).map_err(|e| failure(e.to_string())));
    text.transpose()
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(replay_effect, module)?)?;
    module.add_function(wrap_pyfunction!(connect_control, module)?)?;
    module.add_function(wrap_pyfunction!(next_operation, module)?)?;
    module.add_function(wrap_pyfunction!(send_outcome, module)?)?;
    module.add_function(wrap_pyfunction!(close_control, module)?)?;
    module.add_function(wrap_pyfunction!(seeded_turn, module)?)?;
    module.add_function(wrap_pyfunction!(seeded, module)?)?;
    module.add_function(wrap_pyfunction!(runs_seeded, module)?)?;
    module.add_function(wrap_pyfunction!(is_ordered, module)?)?;
    module.add_function(wrap_pyfunction!(holds_statement, module)?)?;
    module.add_function(wrap_pyfunction!(serves_answer, module)?)?;
    module.add_function(wrap_pyfunction!(seeded_address, module)?)?;
    module.add_function(wrap_pyfunction!(seeded_stand_in, module)?)?;
    module.add_function(wrap_pyfunction!(session_after, module)?)?;
    module.add_function(wrap_pyfunction!(session_deadline, module)?)
}
