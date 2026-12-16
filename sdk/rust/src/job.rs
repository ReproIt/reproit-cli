//! Jobs (ops without an inbound HTTP request) and forced captures.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::client::Client;
use crate::layer::{MAX_BODY, begin, finish};
use crate::op::{Mode, OP, Op, new_id};

/// Runs `f(payload)` as the op of a job, for example a queue message or a cron run. An `Err`
/// ends the op with status 500, the type name of `E` as `kind`, and its `Display` as `message`.
///
/// # Errors
/// The error of `f`, unchanged.
/// # Panics
/// In the replay of this job, when the engine sends no ticks or no payload of type `T`.
pub async fn run_op<T, R, E, F, Fut>(name: &str, payload: T, f: F) -> Result<R, E>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<R, E>>,
    E: std::fmt::Display,
{
    static ACTIVE: OnceLock<Option<(Arc<Client>, Mode)>> = OnceLock::new();
    // Replay runs only the first call of the recorded job as the op.
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    let active = ACTIVE.get_or_init(|| crate::ReproitLayer::from_env().active).clone();
    let var = |key| std::env::var(key).ok();
    let this = var("REPROIT_REPLAY_JOB").as_deref() == Some(name) && !CLAIMED.swap(true, SeqCst);
    let id = active.as_ref().and_then(|(_, mode)| match mode {
        Mode::Record => new_id(16),
        Mode::Replay => var("REPROIT_REPLAY_OP").filter(|_| this),
    });
    let text = serde_json::to_string(&payload).ok().filter(|t| t.len() <= MAX_BODY);
    let link = Op::with(|op| (op.trace.clone(), Some(op.id.clone())));
    let link = link.or_else(|| Some((new_id(32)?, None)));
    let (Some((client, mode)), Some(id), Some(text), Some(link)) = (active, id, text, link) else {
        return f(payload).await;
    };
    let req = json!({"method": "JOB", "target": format!("/{name}"), "headers": [],
                     "body": {"text": text}});
    let Some((op, reply)) = begin(&client, mode, (id, link.0, link.1), req).await else {
        assert!(mode == Mode::Record, "reproit: no ticks for the replay of job {name}");
        return f(payload).await;
    };
    let payload = match mode {
        Mode::Record => payload,
        Mode::Replay => serde_json::from_str(reply["payload"]["text"].as_str().unwrap_or_default())
            .unwrap_or_else(|e| panic!("reproit: bad recorded payload for job {name}: {e}")),
    };
    let out = OP.scope(op.clone(), async move { f(payload).await }).await;
    let (kind, status) = (std::any::type_name::<E>(), if out.is_ok() { 200 } else { 500 });
    let error = |e: &E| json!({"kind": kind, "message": e.to_string(), "frame": null});
    let error = out.as_ref().err().map_or(Value::Null, error);
    finish(&client, &op, (status, error, None)).await;
    out
}

/// Marks the current op for a capture with `reason`, also when its status is 2xx. The first
/// reason wins, cut to 1,000 characters. Outside an op it does nothing.
pub fn capture_now(reason: &str) {
    Op::with(|op| {
        op.state().reason.get_or_insert_with(|| reason.chars().take(1000).collect());
    });
}

/// A production-safe assertion: a false `condition` calls [`capture_now`] with `reason`. It
/// never panics.
pub fn assert(condition: bool, reason: &str) {
    if !condition {
        capture_now(reason);
    }
}

/// Marks a code path that must not run: it calls [`capture_now`] with `reason`. It never panics.
pub fn unreachable(reason: &str) {
    capture_now(reason);
}
