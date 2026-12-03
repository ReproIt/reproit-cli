//! Tasks, jobs, and cron runs. Replaces `tokio::spawn`.
//!
//! - `spawn` runs a future as a `task` operation, a child of the current
//!   operation. Its ID is derived from the parent, so replay finds it again.
//! - A job is one queue message, handled as a `job` operation. The enqueuing
//!   operation wraps the payload with `job::envelope`, so the job knows its
//!   parent and its ID. In replay the queue is not read: the CLI runs each
//!   recorded job through the registered handler.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, RwLock};

use futures_util::FutureExt as _;
use reproit_record::{Body, Call, ErrorIdentity, Input, OperationId, Outcome};
use serde_json::{Value, json};

use crate::mode::{self, Mode, OPERATION, OpContext};

/// Spawns a task that keeps the operation context. A task spawned outside an
/// operation, or during startup, is a background task (a worker or poll
/// loop that outlives startup): it belongs to no operation (decision 17).
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let parent = mode::current().filter(|parent| parent.id != OperationId::startup());
    let Some(parent) = parent else {
        return tokio::spawn(mode::detached(future));
    };
    if !parent.sampled {
        // A task of a request that was not sampled is not recorded either. It
        // keeps a context, so `fail` and a panic in it still have one.
        let child = OpContext::not_sampled(parent.next_task_id(), parent.name.clone());
        return tokio::spawn(OPERATION.scope(child, future));
    }
    let child = OpContext::new(parent.next_task_id(), format!("task of {}", parent.name));
    let call = || Call::Spawn {
        child: child.id.clone(),
    };
    if let Err(mode::HookError::Diverged(reason)) = mode::effect_sync(call, || Ok(Value::Null)) {
        mode::diverged(&reason);
    }
    let recorder = mode::recorder();
    if let Some(recorder) = recorder {
        let (id, name) = (child.id.clone(), child.name.clone());
        mode::guarded(|| recorder.begin(id, name, Some(parent.id.clone()), Input::Task {}));
    }
    let scoped = OPERATION.scope(Arc::clone(&child), AssertUnwindSafe(future).catch_unwind());
    tokio::spawn(async move {
        let result = scoped.await;
        if let Some(recorder) = mode::recorder() {
            let outcome = finished(&child, result.is_ok());
            mode::guarded(|| recorder.end(&child.id, outcome));
        }
        match result {
            Ok(output) => output,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

type Handler =
    Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

static HANDLERS: LazyLock<RwLock<HashMap<String, Handler>>> = LazyLock::new(Default::default);

/// Registers the handler for a job name. The worker loop and replay both run
/// jobs through it.
pub fn register<F, Fut>(name: &str, handler: F)
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    let handler: Handler = Arc::new(move |message| Box::pin(handler(message)));
    if let Ok(mut handlers) = HANDLERS.write() {
        handlers.insert(name.to_owned(), handler);
    }
}

/// Wraps a job payload for the queue. Call it in the operation that enqueues
/// the job, so the job records that operation as its parent.
pub fn envelope(name: &str, payload: &Value) -> Value {
    let (id, parent) = match mode::current() {
        Some(context) => (Some(context.next_job_id()), Some(context.id.clone())),
        None => (None, None),
    };
    json!({ "job": name, "id": id, "parent": parent, "payload": payload })
}

/// Runs a queue consumer loop. In replay the loop does not run, because the
/// CLI runs each recorded job.
pub fn spawn_worker<F>(worker: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    if mode::mode() != Mode::Replay {
        tokio::spawn(worker);
    }
}

/// Handles one message from the queue as a `job` operation.
pub async fn dispatch(message: &str) -> Result<(), String> {
    let envelope: Value = serde_json::from_str(message).map_err(|error| error.to_string())?;
    let name = envelope["job"].as_str().unwrap_or_default().to_owned();
    let id = envelope["id"]
        .as_str()
        .and_then(|id| OperationId::try_from(id.to_owned()).ok())
        .unwrap_or_else(mode::next_http_id);
    let parent = envelope["parent"]
        .as_str()
        .and_then(|p| OperationId::try_from(p.to_owned()).ok());
    let payload = envelope["payload"].clone();
    let context = OpContext::new(id, name.clone());
    if let Some(recorder) = mode::recorder() {
        let input = Input::Job {
            message: payload.clone(),
        };
        let (id, name) = (context.id.clone(), name.clone());
        mode::guarded(|| recorder.begin(id, name, parent, input));
    }
    let outcome = run_job_operation(Arc::clone(&context), &name, payload).await;
    let failed = outcome.is_failure();
    if let Some(recorder) = mode::recorder() {
        mode::guarded(|| recorder.end(&context.id, outcome));
    }
    if failed {
        Err(format!("job {name} failed"))
    } else {
        Ok(())
    }
}

/// Runs the registered handler for `name` inside the job's operation and
/// returns its outcome. Replay calls it for each recorded job.
pub(crate) async fn run_job_operation(
    context: Arc<OpContext>,
    name: &str,
    message: Value,
) -> Outcome {
    let handler = HANDLERS
        .read()
        .ok()
        .and_then(|handlers| handlers.get(name).cloned());
    let Some(handler) = handler else {
        // Like a removed route: replay reports the job as stale.
        let mut outcome = job_outcome(
            &context,
            Some(format!("no handler is registered for job {name}")),
        );
        outcome.status = 404;
        return outcome;
    };
    context.mark_handled();
    let call = AssertUnwindSafe(handler(message)).catch_unwind();
    match OPERATION.scope(Arc::clone(&context), call).await {
        Ok(Ok(())) => job_outcome(&context, None),
        Ok(Err(error)) => job_outcome(&context, Some(error)),
        Err(_) => job_outcome(&context, Some("the job handler panicked".into())),
    }
}

fn job_outcome(context: &OpContext, error: Option<String>) -> Outcome {
    let identity = context.failure().or_else(|| {
        error.map(|message| ErrorIdentity {
            error_type: "job_error".into(),
            frame: String::new(),
            route: context.name.clone(),
            function: String::new(),
            message,
        })
    });
    let status = if identity.is_some() { 500 } else { 200 };
    Outcome::new(status, Vec::new(), Body::Empty, identity)
}

fn finished(context: &OpContext, completed: bool) -> Outcome {
    job_outcome(
        context,
        (!completed).then(|| "the task panicked".to_owned()),
    )
}
