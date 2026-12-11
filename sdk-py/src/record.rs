//! Record mode: the operation life of `Recorder`, as the Rust SDK uses it.
//! Each function is a no-op outside record mode and never raises.

use std::time::Duration;

use pyo3::prelude::*;
use pyo3::types::PyBytes;
use reproit_engine::buffer::Recorder;
use reproit_record::limits::{BODY_BYTES, UPLOAD_DRAIN};
use reproit_record::{Body, Call, ErrorIdentity, Input, OperationId, Outcome};
use serde_json::{Value, json};

use crate::{guarded, operation_id, parse, recorder};

type Headers = Vec<(String, String)>;

/// Runs `work` with the recorder of record mode, guarded.
fn with<T>(work: impl FnOnce(&'static Recorder) -> PyResult<T>) -> Option<T> {
    let recorder = recorder()?;
    guarded(|| work(recorder))
}

fn error_of(json: Option<&str>) -> PyResult<Option<ErrorIdentity>> {
    json.map(|json| parse("error", json)).transpose()
}

/// Whether an inbound request records in full (`[record] sample`). Asked
/// once, before any hook runs. Outside record mode every request records.
#[pyfunction]
fn sample(name: &str) -> bool {
    with(|r| Ok(r.sample(name))).unwrap_or(true)
}

/// Opens an operation. `input_json` is the record format `{kind, input}`. An
/// HTTP request begins with its head, and `input_http` adds the body.
#[pyfunction]
#[pyo3(signature = (id, name, parent, input_json))]
fn begin(id: &str, name: &str, parent: Option<&str>, input_json: &str) {
    with(|r| {
        let parent = parent.map(operation_id).transpose()?;
        let input: Input = parse("input", input_json)?;
        r.begin(operation_id(id)?, name.to_owned(), parent, input);
        Ok(())
    });
}

/// The request with its body, once the SDK has read it (decision 327).
#[pyfunction]
#[pyo3(signature = (id, method, path, headers, body, content_type))]
fn input_http(
    id: &str,
    method: &str,
    path: &str,
    headers: Headers,
    body: &[u8],
    content_type: Option<&str>,
) {
    with(|r| {
        let body = Body::capture(body, content_type, BODY_BYTES);
        let input = Input::Http {
            method: method.to_owned(),
            path: path.to_owned(),
            headers,
            body,
        };
        r.input(&operation_id(id)?, input);
        Ok(())
    });
}

/// Ends an operation with its outcome. Returns the capture ID when the
/// operation was captured at once.
#[pyfunction]
#[pyo3(signature = (id, status, headers, body, content_type, error_json))]
fn end(
    id: &str,
    status: u16,
    headers: Headers,
    body: &[u8],
    content_type: Option<&str>,
    error_json: Option<&str>,
) -> Option<String> {
    with(|r| {
        let body = Body::capture(body, content_type, BODY_BYTES);
        let outcome = Outcome::undigested(status, headers, body, error_of(error_json)?);
        Ok(r.end(&operation_id(id)?, outcome).map(|id| id.to_string()))
    })
    .flatten()
}

/// The caller dropped the operation before its end (decision 303).
#[pyfunction]
fn cancel(id: &str, error_json: &str) {
    with(|r| {
        let error = parse("error", error_json)?;
        r.cancel(&operation_id(id)?, error);
        Ok(())
    });
}

/// Ends the startup operation, with the failure of the startup if any.
#[pyfunction]
#[pyo3(signature = (error_json))]
fn finish_startup(error_json: Option<&str>) {
    with(|r| {
        let outcome = Outcome::new(200, Vec::new(), Body::Empty, error_of(error_json)?);
        r.end(&OperationId::startup(), outcome);
        Ok(())
    });
}

/// One finished call of an operation. `result_json` is `{"ok": ...}` or
/// `{"error": ...}`.
#[pyfunction]
fn effect(id: &str, call_json: &str, result_json: &str) {
    with(|r| {
        let call: Call = parse("call", call_json)?;
        let result: Value = parse("result", result_json)?;
        r.effect(&operation_id(id)?, call, result);
        Ok(())
    });
}

/// A call that can wait started (decision 240). The ticket ends it.
#[pyfunction]
fn pending(id: &str, call_json: &str) -> Option<u64> {
    with(|r| Ok(r.pending(&operation_id(id)?, &parse("call", call_json)?))).flatten()
}

/// The call of `ticket` has its result (`answered`), or the app dropped it.
#[pyfunction]
fn settled(ticket: u64, answered: bool) {
    with(|r| {
        r.settled(ticket, answered);
        Ok(())
    });
}

#[pyfunction]
fn mark_incomplete(id: &str, reason: &str) {
    with(|r| {
        r.mark_incomplete(&operation_id(id)?, reason);
        Ok(())
    });
}

/// An error that ends the process: the journal gets it before the exit.
#[pyfunction]
#[pyo3(signature = (id, error_json))]
fn fatal(id: Option<&str>, error_json: &str) {
    with(|r| {
        let id = id.map(operation_id).transpose()?;
        r.fatal(id.as_ref(), &parse("error", error_json)?);
        Ok(())
    });
}

/// A request that `[record] sample` left out: only its ID and method go to
/// the journal, so a crash still gives a capture.
#[pyfunction]
fn begin_unsampled(id: &str, method: &str) {
    with(|r| {
        r.begin_unsampled(&operation_id(id)?, method);
        Ok(())
    });
}

/// Ends a request that was not sampled. A failure gives an incomplete
/// capture with the request line and the request ID header.
#[pyfunction]
#[pyo3(signature = (id, name, status, error_json, method, path, request_id))]
fn end_unsampled(
    id: &str,
    name: &str,
    status: u16,
    error_json: Option<&str>,
    method: &str,
    path: &str,
    request_id: Option<&str>,
) {
    with(|r| {
        let headers = request_id.map(|v| ("x-request-id".to_owned(), v.to_owned()));
        let input = Input::Http {
            method: method.to_owned(),
            path: path.to_owned(),
            headers: headers.into_iter().collect(),
            body: Body::Empty,
        };
        let error = error_of(error_json)?;
        r.end_unsampled(&operation_id(id)?, status, error, || {
            (name.to_owned(), input)
        });
        Ok(())
    });
}

/// Whether a failure now is captured (decision 242). It never raises.
#[pyfunction]
fn capturing() -> bool {
    with(|r| Ok(r.capturing())).unwrap_or(false)
}

/// Record-mode counters, for tests and diagnostics, as JSON.
#[pyfunction]
fn stats() -> String {
    let stats = with(|r| {
        Ok(json!({
            "captures": r.captures(),
            "uploaded": r.uploader().uploaded(),
            "dropped": r.dropped(),
            "spooled": r.uploader().spooled(),
            "journal": r.journal().is_some(),
        }))
    });
    stats.unwrap_or_else(|| json!({})).to_string()
}

/// Shutdown: assembles the captures that wait for overlapping operations,
/// uploads the queue for at most 5 seconds, writes the rest to the spool,
/// and marks the journal clean. A shutdown is not a crash.
#[pyfunction]
fn shutdown(py: Python<'_>) {
    py.detach(|| {
        with(|r| {
            r.settle_captures(true);
            r.uploader().drain(UPLOAD_DRAIN);
            r.finish_clean(false);
            Ok(())
        })
    });
}

/// The process exits: queued captures go to the spool with no network, and
/// the journal is deleted when nothing in it is unfinished and `keep` is
/// false.
#[pyfunction]
fn finish_clean(py: Python<'_>, keep: bool) {
    py.detach(|| {
        with(|r| {
            r.uploader().drain(Duration::ZERO);
            r.finish_clean(keep);
            Ok(())
        })
    });
}

/// A body in the record format, as JSON, for a driver that records one.
#[pyfunction]
#[pyo3(signature = (body, content_type))]
fn capture_body(body: &[u8], content_type: Option<&str>) -> String {
    let body = Body::capture(body, content_type, BODY_BYTES);
    serde_json::to_string(&body).unwrap_or_else(|_| "{\"encoding\":\"empty\"}".into())
}

/// The bytes of a stored body, or `None` when only its digest is stored.
#[pyfunction]
fn body_bytes<'py>(py: Python<'py>, body_json: &str) -> PyResult<Option<Bound<'py, PyBytes>>> {
    let body: Body = parse("body", body_json)?;
    Ok(body.to_bytes().map(|bytes| PyBytes::new(py, &bytes)))
}

/// The digest of a secret crypto input or key. A mask is its own digest.
#[pyfunction]
fn crypto_digest(bytes: &[u8]) -> String {
    reproit_engine::redact::crypto_digest(bytes)
}

/// The input digest of a crypto call over JSON (JWT claims), after redaction.
#[pyfunction]
fn crypto_json_digest(json: &str) -> String {
    let redactor =
        recorder().map_or_else(reproit_engine::buffer::rules_redactor, Recorder::redactor);
    redactor.crypto_json_digest(json)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(sample, module)?)?;
    module.add_function(wrap_pyfunction!(begin, module)?)?;
    module.add_function(wrap_pyfunction!(input_http, module)?)?;
    module.add_function(wrap_pyfunction!(end, module)?)?;
    module.add_function(wrap_pyfunction!(cancel, module)?)?;
    module.add_function(wrap_pyfunction!(finish_startup, module)?)?;
    module.add_function(wrap_pyfunction!(effect, module)?)?;
    module.add_function(wrap_pyfunction!(pending, module)?)?;
    module.add_function(wrap_pyfunction!(settled, module)?)?;
    module.add_function(wrap_pyfunction!(mark_incomplete, module)?)?;
    module.add_function(wrap_pyfunction!(fatal, module)?)?;
    module.add_function(wrap_pyfunction!(begin_unsampled, module)?)?;
    module.add_function(wrap_pyfunction!(end_unsampled, module)?)?;
    module.add_function(wrap_pyfunction!(capturing, module)?)?;
    module.add_function(wrap_pyfunction!(stats, module)?)?;
    module.add_function(wrap_pyfunction!(shutdown, module)?)?;
    module.add_function(wrap_pyfunction!(finish_clean, module)?)?;
    module.add_function(wrap_pyfunction!(capture_body, module)?)?;
    module.add_function(wrap_pyfunction!(body_bytes, module)?)?;
    module.add_function(wrap_pyfunction!(crypto_digest, module)?)?;
    module.add_function(wrap_pyfunction!(crypto_json_digest, module)?)
}
