//! The mode is chosen once, at startup, from `REPROIT_MODE`:
//!
//! - `record` (the default): hooks call the real system and the engine
//!   records each call. An SDK fault never reaches the app: the capture is
//!   dropped and counted. `[record] sample` can leave a request out: its
//!   hooks then run as in `off` mode, and only a failure in it is reported.
//! - `replay`: hooks never call a real system. Each call gets its recorded
//!   result from the CLI over the replay socket. A call with no recording
//!   stops the replay. Seeded replay is the exception: database and cache
//!   calls run live against the CLI's temporary servers and are reported.
//! - `off`: hooks call the real system and nothing else happens.
//!
//! This module also holds the operation context, the one helper every hook
//! uses (`effect`), and the assertion hook `fail`.

use std::future::Future;
use std::panic::{AssertUnwindSafe, Location};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use reproit_engine::buffer::Recorder;
use reproit_engine::serve::{
    ENV_MODE, ENV_SEEDED_DATABASE, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS, ENV_SOCKET, ENV_TOKEN,
    ReplayClient, ReplayError, is_ordered_state_call,
};
use reproit_record::limits::UPLOAD_DRAIN;
use reproit_record::{Body, Call, ErrorIdentity, Input, OperationId, Outcome};
use serde_json::{Value, json};

use crate::function::function_at;

pub const SDK_NAME: &str = "reproit-rust";
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Record,
    Replay,
    Off,
}

enum Runtime {
    Off,
    Record(Arc<Recorder>),
    Replay(ReplayClient),
}

/// The servers of a seeded replay, from the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seeded {
    /// The directory of the Postgres socket `.s.PGSQL.5432`.
    pub(crate) postgres_dir: PathBuf,
    pub(crate) database: String,
    pub(crate) redis_socket: PathBuf,
}

impl Seeded {
    /// All three values, or none. A partial set is a CLI fault, and replay
    /// fails closed on it.
    fn from_values(
        postgres: Option<String>,
        database: Option<String>,
        redis: Option<String>,
    ) -> Result<Option<Seeded>, String> {
        let present = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.is_empty());
        match (present(&postgres), present(&database), present(&redis)) {
            (false, false, false) => Ok(None),
            (true, true, true) => Ok(Some(Seeded {
                postgres_dir: PathBuf::from(postgres.unwrap_or_default()),
                database: database.unwrap_or_default(),
                redis_socket: PathBuf::from(redis.unwrap_or_default()),
            })),
            _ => Err(format!(
                "seeded replay needs {ENV_SEEDED_POSTGRES}, {ENV_SEEDED_DATABASE}, and \
                 {ENV_SEEDED_REDIS} together"
            )),
        }
    }
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static SEEDED: OnceLock<Seeded> = OnceLock::new();
static STARTUP: OnceLock<Arc<OpContext>> = OnceLock::new();
static STARTUP_DONE: AtomicBool = AtomicBool::new(false);
static NEXT_HTTP: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Set while the SDK itself runs engine code, so the panic hook does not
    /// count an SDK fault as an app failure.
    static IN_SDK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The state of one running operation.
pub(crate) struct OpContext {
    pub(crate) id: OperationId,
    pub(crate) name: String,
    next_seq: AtomicU32,
    next_task: AtomicU32,
    next_job: AtomicU32,
    failure: Mutex<Option<ErrorIdentity>>,
    /// Set when a route or job handler took the operation's input.
    handled: AtomicBool,
    /// False for a request that `[record] sample` left out: its hooks run as
    /// in `off` mode, and only a failure is reported.
    pub(crate) sampled: bool,
}

impl OpContext {
    pub(crate) fn new(id: OperationId, name: String) -> Arc<OpContext> {
        OpContext::with_sample(id, name, true)
    }

    /// The context of a request that `[record] sample` left out, or of a
    /// task that such a request spawned.
    pub(crate) fn not_sampled(id: OperationId, name: String) -> Arc<OpContext> {
        OpContext::with_sample(id, name, false)
    }

    fn with_sample(id: OperationId, name: String, sampled: bool) -> Arc<OpContext> {
        Arc::new(OpContext {
            id,
            name,
            next_seq: AtomicU32::new(0),
            next_task: AtomicU32::new(0),
            next_job: AtomicU32::new(0),
            failure: Mutex::new(None),
            handled: AtomicBool::new(false),
            sampled,
        })
    }

    pub(crate) fn next_task_id(&self) -> OperationId {
        self.id
            .child('t', self.next_task.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn next_job_id(&self) -> OperationId {
        self.id
            .child('j', self.next_job.fetch_add(1, Ordering::Relaxed))
    }

    /// The first failure recorded by a panic or by `fail`.
    pub(crate) fn failure(&self) -> Option<ErrorIdentity> {
        self.failure.lock().ok().and_then(|guard| guard.clone())
    }

    pub(crate) fn mark_handled(&self) {
        self.handled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn handled(&self) -> bool {
        self.handled.load(Ordering::Relaxed)
    }

    fn set_failure(&self, identity: ErrorIdentity) {
        if let Ok(mut guard) = self.failure.lock() {
            guard.get_or_insert(identity);
        }
    }
}

tokio::task_local! {
    pub(crate) static OPERATION: Arc<OpContext>;
    /// Set in a background task, which belongs to no operation, also while
    /// startup still runs.
    static DETACHED: ();
}

/// Runs `future` outside any operation.
pub(crate) fn detached<F: Future>(future: F) -> impl Future<Output = F::Output> {
    DETACHED.scope((), future)
}

/// Starts the SDK. Call it first in `main`, through `reproit::init!()`, which
/// passes the git revision that the build embedded.
pub fn init_with_revision(revision: &str) {
    if RUNTIME.get().is_some() {
        return;
    }
    let runtime = match std::env::var(ENV_MODE).as_deref() {
        Ok("off") => Runtime::Off,
        Ok("replay") => connect_replay(),
        Ok("record") | Err(_) => record_runtime(revision).unwrap_or_else(|reason| {
            eprintln!("reproit: record mode is off: {reason}");
            Runtime::Off
        }),
        Ok(other) => {
            eprintln!("reproit: unknown REPROIT_MODE {other:?}, using off");
            Runtime::Off
        }
    };
    let _ = RUNTIME.set(runtime);
    let startup = OpContext::new(OperationId::startup(), "startup".into());
    let _ = STARTUP.set(Arc::clone(&startup));
    install_panic_hook();
    if let Some(Runtime::Record(recorder)) = RUNTIME.get() {
        let recorder: &'static Recorder = recorder;
        guarded(|| recorder.watch_disk());
        guarded(|| recorder.watch_captures());
        guarded(|| recorder.watch_memory());
        guarded(|| {
            recorder.begin(
                startup.id.clone(),
                "startup".into(),
                None,
                Input::Startup {},
            );
        });
    }
}

pub fn mode() -> Mode {
    match RUNTIME.get() {
        Some(Runtime::Record(_)) => Mode::Record,
        Some(Runtime::Replay(_)) => Mode::Replay,
        Some(Runtime::Off) | None => Mode::Off,
    }
}

fn record_runtime(revision: &str) -> Result<Runtime, String> {
    let recorder = Recorder::from_environment(revision, "rust", SDK_VERSION)?;
    Ok(Runtime::Record(Arc::new(recorder)))
}

/// Replay fails closed: without the CLI socket nothing may run.
fn connect_replay() -> Runtime {
    let socket = std::env::var(ENV_SOCKET).unwrap_or_default();
    let token = std::env::var(ENV_TOKEN).unwrap_or_default();
    let var = |name| std::env::var(name).ok();
    let seeded = Seeded::from_values(
        var(ENV_SEEDED_POSTGRES),
        var(ENV_SEEDED_DATABASE),
        var(ENV_SEEDED_REDIS),
    );
    match seeded {
        Ok(Some(seeded)) => drop(SEEDED.set(seeded)),
        Ok(None) => {}
        Err(reason) => {
            eprintln!("reproit: {reason}");
            std::process::exit(70);
        }
    }
    match ReplayClient::connect(Path::new(&socket), &token, SDK_NAME, SDK_VERSION) {
        Ok(client) => Runtime::Replay(client),
        Err(error) => {
            eprintln!("reproit: replay mode cannot reach the CLI at {socket:?}: {error}");
            std::process::exit(70);
        }
    }
}

/// The seeded servers, in a seeded replay only.
pub(crate) fn seeded() -> Option<&'static Seeded> {
    SEEDED.get()
}

/// True when a call runs live in this replay: a call of a system with a seed
/// part in a seeded replay. Every other call still comes from the recording.
fn runs_live(seeded: bool, call: &Call) -> bool {
    seeded && call.runs_seeded()
}

pub(crate) fn replay_socket() -> Option<(PathBuf, String)> {
    let socket = std::env::var(ENV_SOCKET).ok()?;
    let token = std::env::var(ENV_TOKEN).ok()?;
    Some((PathBuf::from(socket), token))
}

/// The operation the current task belongs to. Before serving starts, calls
/// outside a request belong to the startup operation. After that they belong
/// to no operation, as do calls in a background task.
pub(crate) fn current() -> Option<Arc<OpContext>> {
    OPERATION.try_with(Arc::clone).ok().or_else(|| {
        if STARTUP_DONE.load(Ordering::Acquire) || DETACHED.try_with(|()| ()).is_ok() {
            None
        } else {
            STARTUP.get().cloned()
        }
    })
}

pub(crate) fn recorder() -> Option<&'static Recorder> {
    match RUNTIME.get() {
        Some(Runtime::Record(recorder)) => Some(recorder),
        _ => None,
    }
}

/// Uploads the queued captures for at most 5 seconds and writes the rest to
/// the spool. `serve` calls it before it returns. Call it yourself when the
/// app ends another way. It does nothing outside record mode.
pub async fn shutdown() {
    if let Some(recorder) = recorder() {
        let drain = move || {
            // A capture that still waits for overlapping operations goes now.
            guarded(|| recorder.settle_captures(true));
            guarded(|| recorder.uploader().drain(UPLOAD_DRAIN))
        };
        let _ = tokio::task::spawn_blocking(drain).await;
        // A shutdown is not a crash: the journal must not report its
        // unfinished operations. With none and an empty spool it is deleted.
        guarded(|| recorder.finish_clean(false));
    }
}

/// Ends the startup operation. Serving calls this once.
pub(crate) fn finish_startup() {
    if STARTUP_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    if let (Some(recorder), Some(startup)) = (recorder(), STARTUP.get()) {
        let outcome = Outcome::new(200, Vec::new(), Body::Empty, startup.failure());
        guarded(|| recorder.end(&startup.id, outcome));
    }
}

pub(crate) fn next_http_id() -> OperationId {
    let index = NEXT_HTTP.fetch_add(1, Ordering::Relaxed);
    OperationId::try_from(format!("h{index}")).unwrap_or_else(|_| OperationId::startup())
}

/// Runs engine code in record mode. A panic is caught, so an SDK fault never
/// reaches the app.
pub(crate) fn guarded<T>(work: impl FnOnce() -> T) -> Option<T> {
    IN_SDK.with(|flag| flag.set(true));
    let result = std::panic::catch_unwind(AssertUnwindSafe(work)).ok();
    IN_SDK.with(|flag| flag.set(false));
    result
}

/// Why a hooked call has no result.
#[derive(Debug, Clone)]
pub(crate) enum HookError {
    /// The call failed. The value is the recorded or live error.
    Failed(Value),
    /// Replay has no recording for the call.
    Diverged(String),
}

/// The one shape of every hook: the record path and the replay path side by
/// side. `live` returns the call's result as JSON, `Ok` or `Err`. The app gets
/// the same JSON back in every mode, so record and replay run the same code.
pub(crate) async fn effect<F, Fut>(call: impl FnOnce() -> Call, live: F) -> Result<Value, HookError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Value, Value>>,
{
    match (RUNTIME.get(), current()) {
        (Some(Runtime::Replay(client)), context) => {
            let call = call();
            if !runs_live(seeded().is_some(), &call) {
                return replay(client, context, &call);
            }
            wait_turn(client, context.as_deref(), &call).await?;
            let result = live().await;
            report_seeded(client, context.as_deref(), &call, &result)?;
            result.map_err(HookError::Failed)
        }
        (Some(Runtime::Record(recorder)), Some(context)) if context.sampled => {
            let call = call();
            let result = live().await;
            record(recorder, &context, call, &result);
            result.map_err(HookError::Failed)
        }
        _ => live().await.map_err(HookError::Failed),
    }
}

/// `effect` for a call whose live result for the app differs from what is
/// recorded: `live` returns both, and replay rebuilds the app value from the
/// recording with `from_recorded`.
pub(crate) async fn effect_with<T, F, Fut>(
    call: impl FnOnce() -> Call,
    live: F,
    from_recorded: impl FnOnce(Value) -> T,
) -> Result<T, HookError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(Value, T), Value>>,
{
    match (RUNTIME.get(), current()) {
        (Some(Runtime::Replay(client)), context) => {
            let call = call();
            if !runs_live(seeded().is_some(), &call) {
                return replay(client, context, &call).map(from_recorded);
            }
            wait_turn(client, context.as_deref(), &call).await?;
            let outcome = live().await;
            report_seeded(client, context.as_deref(), &call, &recorded_part(&outcome))?;
            outcome.map(|(_, app)| app).map_err(HookError::Failed)
        }
        (Some(Runtime::Record(recorder)), Some(context)) if context.sampled => {
            let call = call();
            let outcome = live().await;
            record(recorder, &context, call, &recorded_part(&outcome));
            outcome.map(|(_, app)| app).map_err(HookError::Failed)
        }
        _ => live().await.map(|(_, app)| app).map_err(HookError::Failed),
    }
}

/// Marks the current operation incomplete in record mode.
pub(crate) fn mark_incomplete(reason: &str) {
    if let (Some(recorder), Some(context)) = (recorder(), current())
        && context.sampled
    {
        guarded(|| recorder.mark_incomplete(&context.id, reason));
    }
}

/// `effect` for calls that do not wait: the clock, randomness, the
/// environment, and crypto.
pub(crate) fn effect_sync(
    call: impl FnOnce() -> Call,
    live: impl FnOnce() -> Result<Value, Value>,
) -> Result<Value, HookError> {
    match (RUNTIME.get(), current()) {
        (Some(Runtime::Replay(client)), context) => replay(client, context, &call()),
        (Some(Runtime::Record(recorder)), Some(context)) if context.sampled => {
            let call = call();
            let result = live();
            record(recorder, &context, call, &result);
            result.map_err(HookError::Failed)
        }
        _ => live().map_err(HookError::Failed),
    }
}

/// Clock and randomness outside any operation need no recording, so in
/// replay they use the real source.
pub(crate) fn outside_operation_in_replay() -> bool {
    matches!(RUNTIME.get(), Some(Runtime::Replay(_))) && current().is_none()
}

fn recorded_part<T>(outcome: &Result<(Value, T), Value>) -> Result<Value, Value> {
    outcome
        .as_ref()
        .map(|(value, _)| value.clone())
        .map_err(Clone::clone)
}

/// The stored form of a result, in a capture and in a seeded message.
fn wire(result: &Result<Value, Value>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error }),
    }
}

fn record(recorder: &Recorder, context: &OpContext, call: Call, result: &Result<Value, Value>) {
    let wire = wire(result);
    guarded(|| recorder.effect(&context.id, call, wire));
}

/// Seeded replay: waits until the CLI lets this database or cache call run,
/// in the recorded order of the overlapping operations (decision 104). The
/// wait blocks, so it runs on a blocking thread.
async fn wait_turn(
    client: &'static ReplayClient,
    context: Option<&OpContext>,
    call: &Call,
) -> Result<(), HookError> {
    let Some(context) = context.filter(|_| is_ordered_state_call(call)) else {
        return Ok(());
    };
    let operation = context.id.clone();
    let turn = tokio::task::spawn_blocking(move || client.turn(&operation)).await;
    match turn {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(HookError::Diverged(error.to_string())),
        Err(error) => Err(HookError::Diverged(error.to_string())),
    }
}

/// Seeded replay: tells the CLI about a call that ran live. A call outside
/// any operation (a poll loop after startup) runs live and is not reported,
/// because no operation can own it. Replay fails closed when the CLI is gone.
fn report_seeded(
    client: &ReplayClient,
    context: Option<&OpContext>,
    call: &Call,
    result: &Result<Value, Value>,
) -> Result<(), HookError> {
    let Some(context) = context else {
        return Ok(());
    };
    let seq = context.next_seq.fetch_add(1, Ordering::Relaxed);
    client
        .seeded(&context.id, seq, call, &wire(result))
        .map_err(|error| HookError::Diverged(error.to_string()))
}

fn replay(
    client: &ReplayClient,
    context: Option<Arc<OpContext>>,
    call: &Call,
) -> Result<Value, HookError> {
    let Some(context) = context else {
        return Err(HookError::Diverged(format!(
            "{} outside any operation",
            call.summary()
        )));
    };
    ask(client, &context, call).map(|(_, value)| value)
}

/// In replay, the recorded position and result of `call`. `None` in other
/// modes. Hooks that must not run their live part in replay use it, and
/// virtual timers use the position to fire in recorded order.
pub(crate) fn replay_lookup(call: &Call) -> Option<Result<(u32, Value), HookError>> {
    let Some(Runtime::Replay(client)) = RUNTIME.get() else {
        return None;
    };
    let context = current()?;
    Some(ask(client, &context, call))
}

fn ask(client: &ReplayClient, context: &OpContext, call: &Call) -> Result<(u32, Value), HookError> {
    let seq = context.next_seq.fetch_add(1, Ordering::Relaxed);
    let (position, wire) = client
        .effect(&context.id, seq, call)
        .map_err(|error| match error {
            ReplayError::Diverged(reason) => HookError::Diverged(reason),
            ReplayError::Serve(error) => HookError::Diverged(error.to_string()),
        })?;
    let Value::Object(mut wire) = wire else {
        return Err(HookError::Diverged(format!(
            "{}: bad recording",
            call.summary()
        )));
    };
    match (wire.remove("ok"), wire.remove("error")) {
        (Some(value), _) => Ok((position, value)),
        (None, Some(error)) => Err(HookError::Failed(error)),
        (None, None) => Err(HookError::Diverged(format!(
            "{}: bad recording",
            call.summary()
        ))),
    }
}

/// Marks the current operation as failed, for a bug that does not raise an
/// error. The response does not change. The capture is a failure.
#[track_caller]
pub fn fail(message: &str) {
    let location = Location::caller();
    if let Some(context) = current() {
        context.set_failure(ErrorIdentity {
            error_type: "assertion".into(),
            frame: frame(location.file(), location.line()),
            route: context.name.clone(),
            function: function_at(location.file(), location.line()),
            message: message.chars().take(1_000).collect(),
        });
    }
}

/// An error-level log in app code: the current operation fails, unless
/// `[capture] error_logs = false`. Replay counts it the same way.
pub(crate) fn error_log(file: &str, line: u32, message: &str) {
    if mode() == Mode::Off || !reproit_engine::buffer::capture_rules().error_logs {
        return;
    }
    if let Some(context) = current() {
        context.set_failure(ErrorIdentity {
            error_type: "error_log".into(),
            frame: frame(file, line),
            route: context.name.clone(),
            function: function_at(file, line),
            message: message.to_owned(),
        });
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !IN_SDK.with(std::cell::Cell::get)
            && let Some(context) = current()
        {
            let location = info.location();
            let frame = location
                .map(|l| frame(l.file(), l.line()))
                .unwrap_or_default();
            let function = (location.map(|l| function_at(l.file(), l.line()))).unwrap_or_default();
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let identity = ErrorIdentity {
                error_type: "panic".into(),
                frame,
                route: context.name.clone(),
                function,
                message: message.chars().take(1_000).collect(),
            };
            // The panic may abort the process (`panic = "abort"`, or a panic
            // that cannot unwind), so the journal gets it before the hook
            // returns.
            if let Some(recorder) = recorder() {
                guarded(|| recorder.fatal(Some(&context.id), &identity));
            }
            context.set_failure(identity);
        }
        previous(info);
    }));
}

/// Panics with a clear message when replay has no recording for a call that
/// cannot return an error. The CLI has already recorded the divergence.
pub(crate) fn diverged(reason: &str) -> ! {
    panic!("reproit replay diverged: {reason}")
}

/// `file:line` with `/` separators, so a capture from Windows and a replay on
/// Linux name the same frame.
fn frame(file: &str, line: u32) -> String {
    format!("{}:{line}", file.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reproit_record::System;

    #[test]
    fn seeded_needs_all_three_values() {
        assert_eq!(Seeded::from_values(None, None, None), Ok(None));
        assert_eq!(
            Seeded::from_values(Some(String::new()), None, Some(String::new())),
            Ok(None)
        );
        let seeded = Seeded::from_values(
            Some("/r/pg".into()),
            Some("app".into()),
            Some("/r/redis.sock".into()),
        );
        let expected = Seeded {
            postgres_dir: PathBuf::from("/r/pg"),
            database: "app".into(),
            redis_socket: PathBuf::from("/r/redis.sock"),
        };
        assert_eq!(seeded, Ok(Some(expected)));
        assert!(Seeded::from_values(Some("/r/pg".into()), Some("app".into()), None).is_err());
        assert!(Seeded::from_values(None, None, Some("/r/redis.sock".into())).is_err());
    }

    #[test]
    fn only_database_and_cache_calls_run_live_when_seeded() {
        let database = Call::Database {
            system: System::Postgres,
            sql: "SELECT 1".into(),
            params: Vec::new(),
        };
        let cache = Call::Cache {
            command: "GET".into(),
            args: vec![json!("k")],
        };
        let env = Call::Env { name: "X".into() };
        assert!(runs_live(true, &database));
        assert!(runs_live(true, &cache));
        assert!(!runs_live(true, &env));
        assert!(!runs_live(false, &database));
        assert!(!runs_live(false, &cache));
    }
}
