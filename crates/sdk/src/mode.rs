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

use reproit_engine::buffer::{EXIT_CAPTURE_OFF, Recorder, required_failure};
use reproit_engine::deadline::{ENV_SEEDED_HELD, Held};
use reproit_engine::seed::{ENV_SEEDED_SERVED, Served};
use reproit_engine::serve::{
    ENV_MODE, ENV_SEEDED_DATABASE, ENV_SEEDED_MYSQL, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS,
    ENV_SOCKET, ENV_TOKEN, ReplayClient, ReplayError, is_ordered_state_call, seeded_stand_in,
};
use reproit_record::limits::UPLOAD_DRAIN;
use reproit_record::{Body, Call, ErrorIdentity, Input, OperationId, Outcome, System};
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

/// The servers of a seeded replay, from the CLI. The CLI starts only the
/// stores that the capture used, so each part is optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seeded {
    /// The seeded SQL server and its database, when the capture used SQL.
    pub(crate) sql: Option<SeededSql>,
    /// The seeded Redis socket, when the capture used Redis.
    pub(crate) redis_socket: Option<PathBuf>,
}

/// The seeded SQL server: Postgres at the directory of its socket
/// `.s.PGSQL.5432`, or MySQL at its socket (decision 227).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SeededSql {
    pub(crate) system: System,
    pub(crate) path: PathBuf,
    pub(crate) database: String,
}

impl Seeded {
    /// The seeded stores, or none. A SQL server needs its database, and the
    /// database needs a SQL server. A partial SQL part is a CLI fault, and
    /// replay fails closed on it.
    fn from_values(
        [postgres, mysql]: [Option<String>; 2],
        database: Option<String>,
        redis: Option<String>,
    ) -> Result<Option<Seeded>, String> {
        let given = |value: Option<String>| value.filter(|v| !v.is_empty());
        let server = match (given(postgres), given(mysql)) {
            (Some(dir), None) => Some((System::Postgres, PathBuf::from(dir))),
            (None, Some(socket)) => Some((System::Mysql, PathBuf::from(socket))),
            (None, None) => None,
            (Some(_), Some(_)) => {
                let both =
                    format!("seeded replay takes {ENV_SEEDED_POSTGRES} or {ENV_SEEDED_MYSQL}");
                return Err(format!("{both}, not both"));
            }
        };
        let sql = match (server, given(database)) {
            (Some((system, path)), Some(database)) => Some(SeededSql {
                system,
                path,
                database,
            }),
            (None, None) => None,
            _ => {
                return Err(format!(
                    "seeded replay needs {ENV_SEEDED_POSTGRES} or {ENV_SEEDED_MYSQL} \
                     together with {ENV_SEEDED_DATABASE}"
                ));
            }
        };
        let redis_socket = given(redis).map(PathBuf::from);
        if sql.is_none() && redis_socket.is_none() {
            return Ok(None);
        }
        Ok(Some(Seeded { sql, redis_socket }))
    }
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static SEEDED: OnceLock<Seeded> = OnceLock::new();
/// The statements that seeded replay holds (decision 303).
static HELD: OnceLock<Held> = OnceLock::new();
/// The answered reads that seeded replay serves from the capture (decision 314).
static SERVED: OnceLock<Served> = OnceLock::new();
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
    /// `sampled` is false for a request that `[record] sample` left out, and
    /// for a task that such a request spawned.
    pub(crate) fn new(id: OperationId, name: String, sampled: bool) -> Arc<OpContext> {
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

    /// An error of this operation. `at` is the app's file and line, if known.
    pub(crate) fn error(
        &self,
        error_type: impl Into<String>,
        at: Option<(&str, u32)>,
        message: String,
    ) -> ErrorIdentity {
        ErrorIdentity {
            error_type: error_type.into(),
            frame: at.map(|(file, line)| frame(file, line)).unwrap_or_default(),
            route: self.name.clone(),
            function: at
                .map(|(file, line)| function_at(file, line))
                .unwrap_or_default(),
            message,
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
            stay_off(&reason, &format!("reproit: record mode is off: {reason}"))
        }),
        Ok(other) => stay_off(
            &format!("REPROIT_MODE is {other:?}, not record, replay, or off"),
            &format!("reproit: unknown REPROIT_MODE {other:?}, using off"),
        ),
    };
    let _ = RUNTIME.set(runtime);
    let startup = OpContext::new(OperationId::startup(), "startup".into(), true);
    let _ = STARTUP.set(Arc::clone(&startup));
    install_panic_hook();
    if let Some(Runtime::Record(recorder)) = RUNTIME.get() {
        let recorder: &'static Recorder = recorder;
        guarded(|| recorder.watch_disk());
        guarded(|| recorder.watch_captures());
        // Each record is written at once, so there is nothing to write first.
        guarded(|| recorder.watch_memory(|| {}));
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

/// Record mode cannot run for `reason`. When `reproit.toml` asks for capture
/// the start fails, so the deploy fails as on any config error (decision
/// 256). Otherwise the app runs with `line` in its log.
fn stay_off(reason: &str, line: &str) -> Runtime {
    if let Some(failure) = required_failure(reason) {
        eprintln!("reproit: {failure}");
        std::process::exit(EXIT_CAPTURE_OFF);
    }
    eprintln!("{line}");
    Runtime::Off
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
        [var(ENV_SEEDED_POSTGRES), var(ENV_SEEDED_MYSQL)],
        var(ENV_SEEDED_DATABASE),
        var(ENV_SEEDED_REDIS),
    );
    match seeded {
        Ok(Some(seeded)) => {
            drop(SEEDED.set(seeded));
            let held = var(ENV_SEEDED_HELD).map(|held| serde_json::from_str::<Held>(&held));
            match held.transpose() {
                Ok(held) => drop(HELD.set(held.unwrap_or_default())),
                Err(error) => {
                    eprintln!("reproit: {ENV_SEEDED_HELD} is not valid: {error}");
                    std::process::exit(70);
                }
            }
            let served = var(ENV_SEEDED_SERVED).map(|s| serde_json::from_str::<Served>(&s));
            match served.transpose() {
                Ok(served) => drop(SERVED.set(served.unwrap_or_default())),
                Err(error) => {
                    eprintln!("reproit: {ENV_SEEDED_SERVED} is not valid: {error}");
                    std::process::exit(70);
                }
            }
        }
        Ok(None) => {}
        Err(reason) => {
            eprintln!("reproit: {reason}");
            std::process::exit(70);
        }
    }
    if let Err(reason) = reproit_engine::memory::watch_replay_limit() {
        eprintln!("reproit: {reason}");
        std::process::exit(70);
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

/// A text parameter as the seeded SQL server takes it: the stand-in of a
/// mask in a typed column (decision 325), else the text as it is. The call
/// keeps the mask, as the capture does.
pub(crate) fn seeded_text(text: String) -> String {
    let stand_in = seeded()
        .and_then(|s| s.sql.as_ref())
        .and_then(|_| seeded_stand_in(&text));
    stand_in.unwrap_or(text)
}

/// True when a call runs live in this replay: a call of a system with a seed
/// part in a seeded replay. Every other call still comes from the recording,
/// also a call of a SQL system or of Redis that the CLI did not seed.
fn runs_live(seeded: Option<&Seeded>, call: &Call) -> bool {
    let served = |seeded: &Seeded| match call.statement() {
        Some((system @ (System::Postgres | System::Mysql), ..)) => {
            seeded.sql.as_ref().is_some_and(|sql| sql.system == system)
        }
        Some((System::Redis, ..)) => seeded.redis_socket.is_some(),
        _ => true,
    };
    seeded.is_some_and(|seeded| call.runs_seeded() && served(seeded))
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

/// Whether this process makes captures now, for a health endpoint: record
/// mode is on with a public key, the journal is open, and the disk can be
/// written. It never panics (decision 242).
pub fn capturing() -> bool {
    recorder().is_some_and(|recorder| guarded(|| recorder.capturing()) == Some(true))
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
    crate::hooks::log::warn_if_missing();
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
    let never = std::future::pending();
    run_effect(
        call,
        live,
        |value| value,
        |value| value,
        |value| value,
        never,
    )
    .await
}

/// `effect` for a call that the client ends with a timer of its own. In
/// replay a call pending at the crash ends with the error of `ended`, so the
/// client's timer can end it as it does live (decision 265).
pub(crate) async fn effect_until<F, Fut>(
    call: impl FnOnce() -> Call,
    live: F,
    ended: impl Future<Output = HookError>,
) -> Result<Value, HookError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Value, Value>>,
{
    run_effect(
        call,
        live,
        |value| value,
        |value| value,
        |value| value,
        ended,
    )
    .await
}

/// `effect` for a call whose live result for the app differs from what is
/// recorded: `live` returns both, and replay rebuilds the app value from the
/// recording with `from_recorded`. `ended` is as for `effect_until`.
pub(crate) async fn effect_with<T, F, Fut>(
    call: impl FnOnce() -> Call,
    live: F,
    from_recorded: impl FnOnce(Value) -> T,
    ended: impl Future<Output = HookError>,
) -> Result<T, HookError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(Value, T), Value>>,
{
    run_effect(
        call,
        live,
        |(value, _)| value,
        |(_, app)| app,
        from_recorded,
        ended,
    )
    .await
}

/// The body of `effect` and `effect_with`. `stored_part` borrows the recorded
/// part of a live result, so nothing is cloned when the call is not recorded.
async fn run_effect<R, T, F, Fut>(
    call: impl FnOnce() -> Call,
    live: F,
    stored_part: impl Fn(&R) -> &Value,
    app: impl FnOnce(R) -> T,
    from_recorded: impl FnOnce(Value) -> T,
    ended: impl Future<Output = HookError>,
) -> Result<T, HookError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<R, Value>>,
{
    let result = match (RUNTIME.get(), current()) {
        (Some(Runtime::Replay(client)), context) => {
            let call = call();
            // An answered read with a computed column comes from the capture (314).
            let served = SERVED.get().zip(context.as_deref());
            let served = served.is_some_and(|(served, c)| served.holds(c.id.as_str(), &call));
            if served || !runs_live(seeded(), &call) {
                // A call pending at the crash never answers (decision 240).
                let Some(value) = replay(client, context, &call)? else {
                    return Err(ended.await);
                };
                return Ok(from_recorded(value));
            }
            wait_turn(client, context.as_deref(), &call).await?;
            // A statement with no end in the recording gets no answer from
            // the seeded server either: its deadline ends it (decision 303).
            let held = HELD.get().zip(context.as_deref());
            if held.is_some_and(|(held, context)| held.holds(context.id.as_str(), &call)) {
                let error = ended.await;
                if let HookError::Failed(value) = &error {
                    report_seeded(client, context.as_deref(), &call, Err(value))?;
                }
                return Err(error);
            }
            let result = live().await;
            let wire = result.as_ref().map(&stored_part);
            report_seeded(client, context.as_deref(), &call, wire)?;
            result
        }
        (Some(Runtime::Record(recorder)), Some(context)) if context.sampled => {
            let call = call();
            // A crash before the result leaves the call pending (decision 240).
            let ticket = guarded(|| recorder.pending(&context.id, &call)).flatten();
            let in_flight = InFlight(recorder, ticket);
            let result = live().await;
            in_flight.answered();
            record(recorder, &context, call, result.as_ref().map(&stored_part));
            result
        }
        _ => live().await,
    };
    result.map(app).map_err(HookError::Failed)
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
/// environment, crypto, and the rollback of a dropped transaction. In a
/// seeded replay that rollback runs live, and its turn blocks this thread
/// for at most `TURN_WAIT`.
pub(crate) fn effect_sync(
    call: impl FnOnce() -> Call,
    live: impl FnOnce() -> Result<Value, Value>,
) -> Result<Value, HookError> {
    match (RUNTIME.get(), current()) {
        (Some(Runtime::Replay(client)), context) => {
            let call = call();
            if !runs_live(seeded(), &call) {
                let pending = || HookError::Diverged(format!("{}: pending", call.summary()));
                return replay(client, context, &call)?.ok_or_else(pending);
            }
            let context = context.as_deref();
            if let Some(context) = context.filter(|_| is_ordered_state_call(&call)) {
                let turn = client.turn(&context.id);
                turn.map_err(|error| HookError::Diverged(error.to_string()))?;
            }
            let result = live();
            report_seeded(client, context, &call, result.as_ref())?;
            result.map_err(HookError::Failed)
        }
        (Some(Runtime::Record(recorder)), Some(context)) if context.sampled => {
            let call = call();
            let result = live();
            record(recorder, &context, call, result.as_ref());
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

/// The stored form of a result, in a capture and in a seeded message.
fn wire(result: Result<&Value, &Value>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error }),
    }
}

/// A call in flight (decision 246). It ends when its result comes or when
/// the app drops the future, so a dropped call leaves the registry too.
/// A call in flight. Dropped before `answered`, the app dropped the call.
struct InFlight<'a>(&'a Recorder, Option<u64>);

impl InFlight<'_> {
    fn answered(mut self) {
        if let Some(ticket) = self.1.take() {
            guarded(|| self.0.settled(ticket, true));
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.1 {
            guarded(|| self.0.settled(ticket, false));
        }
    }
}

fn record(recorder: &Recorder, context: &OpContext, call: Call, result: Result<&Value, &Value>) {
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
    match tokio::task::spawn_blocking(move || client.turn(&operation)).await {
        Ok(turn) => turn.map_err(|error| HookError::Diverged(error.to_string())),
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
    result: Result<&Value, &Value>,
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
) -> Result<Option<Value>, HookError> {
    let outside = || HookError::Diverged(format!("{} outside any operation", call.summary()));
    let context = context.ok_or_else(outside)?;
    Ok(ask(client, &context, call)?.map(|(_, value)| value))
}

/// In replay, the recorded position and result of `call`. `None` in other
/// modes. Hooks that must not run their live part in replay use it, and
/// virtual timers use the position to fire in recorded order. `Ok(None)`: the
/// call was pending at the crash, so it never ends.
pub(crate) fn replay_lookup(call: &Call) -> Option<Result<Option<(u32, Value)>, HookError>> {
    let Some(Runtime::Replay(client)) = RUNTIME.get() else {
        return None;
    };
    let context = current()?;
    Some(ask(client, &context, call))
}

fn ask(
    client: &ReplayClient,
    context: &OpContext,
    call: &Call,
) -> Result<Option<(u32, Value)>, HookError> {
    let seq = context.next_seq.fetch_add(1, Ordering::Relaxed);
    let (position, wire) = client
        .effect(&context.id, seq, call)
        .map_err(|error| match error {
            ReplayError::Diverged(reason) => HookError::Diverged(reason),
            ReplayError::Serve(error) => HookError::Diverged(error.to_string()),
        })?;
    let bad = || HookError::Diverged(format!("{}: bad recording", call.summary()));
    let Value::Object(mut wire) = wire else {
        return Err(bad());
    };
    match (wire.remove("ok"), wire.remove("error")) {
        (Some(value), _) => Ok(Some((position, value))),
        (None, Some(error)) => Err(HookError::Failed(error)),
        (None, None) if wire.contains_key("pending") => Ok(None),
        (None, None) => Err(bad()),
    }
}

/// Marks the current operation as failed, for a bug that does not raise an
/// error. The response does not change. The capture is a failure.
#[track_caller]
pub fn fail(message: &str) {
    let location = Location::caller();
    if let Some(context) = current() {
        let at = Some((location.file(), location.line()));
        context.set_failure(context.error("assertion", at, message.chars().take(1_000).collect()));
    }
}

/// An error-level log in app code: the current operation fails, unless
/// `[capture] error_logs = false`. Replay counts it the same way.
pub(crate) fn error_log(file: &str, line: u32, message: &str) {
    if mode() == Mode::Off || !reproit_engine::buffer::capture_rules().error_logs {
        return;
    }
    if let Some(context) = current() {
        context.set_failure(context.error("error_log", Some((file, line)), message.to_owned()));
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !IN_SDK.with(std::cell::Cell::get)
            && let Some(context) = current()
        {
            let at = info.location().map(|l| (l.file(), l.line()));
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let identity = context.error("panic", at, message.chars().take(1_000).collect());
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

    fn sql(system: System, path: &str) -> SeededSql {
        SeededSql {
            system,
            path: PathBuf::from(path),
            database: "app".into(),
        }
    }

    #[test]
    fn seeded_takes_each_store_that_the_capture_used() {
        let none = || [None, None];
        let pg = || [Some("/r/pg".to_owned()), None];
        let (app, redis) = (
            || Some("app".to_owned()),
            || Some("/r/redis.sock".to_owned()),
        );
        assert_eq!(Seeded::from_values(none(), None, None), Ok(None));
        let empty = [Some(String::new()), Some(String::new())];
        assert_eq!(
            Seeded::from_values(empty, None, Some(String::new())),
            Ok(None)
        );
        let redis_socket = Some(PathBuf::from("/r/redis.sock"));
        let postgres = Seeded::from_values(pg(), app(), redis());
        let expected = Seeded {
            sql: Some(sql(System::Postgres, "/r/pg")),
            redis_socket: redis_socket.clone(),
        };
        assert_eq!(postgres, Ok(Some(expected)));
        let mysql = Seeded::from_values([None, Some("/r/mysql.sock".into())], app(), redis());
        let expected = Seeded {
            sql: Some(sql(System::Mysql, "/r/mysql.sock")),
            redis_socket: redis_socket.clone(),
        };
        assert_eq!(mysql, Ok(Some(expected)));
        let both = [Some("/r/pg".into()), Some("/r/mysql.sock".into())];
        assert!(Seeded::from_values(both, app(), redis()).is_err());
        // A SQL server needs its database, and the database needs a server.
        assert!(Seeded::from_values(pg(), None, redis()).is_err());
        assert!(Seeded::from_values(none(), app(), redis()).is_err());
        assert!(Seeded::from_values(none(), app(), None).is_err());
    }

    #[test]
    fn a_capture_with_only_redis_or_only_sql_is_seeded() {
        let redis = Some("/r/redis.sock".to_owned());
        let only_redis = Seeded::from_values([None, None], None, redis);
        let expected = Seeded {
            sql: None,
            redis_socket: Some(PathBuf::from("/r/redis.sock")),
        };
        assert_eq!(only_redis, Ok(Some(expected)));
        let pg = [Some("/r/pg".to_owned()), None];
        let only_postgres = Seeded::from_values(pg, Some("app".into()), None);
        let expected = Seeded {
            sql: Some(sql(System::Postgres, "/r/pg")),
            redis_socket: None,
        };
        assert_eq!(only_postgres, Ok(Some(expected)));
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
        let seeded = |system| Seeded {
            sql: Some(sql(system, "/r/s")),
            redis_socket: Some(PathBuf::from("/r/redis.sock")),
        };
        let postgres = Some(seeded(System::Postgres));
        assert!(runs_live(postgres.as_ref(), &database));
        assert!(runs_live(postgres.as_ref(), &cache));
        assert!(!runs_live(postgres.as_ref(), &env));
        assert!(!runs_live(None, &database));
        assert!(!runs_live(None, &cache));
        // A capture seeds one SQL system: the other comes from the recording.
        let mysql = Some(seeded(System::Mysql));
        assert!(!runs_live(mysql.as_ref(), &database));
        assert!(runs_live(mysql.as_ref(), &cache));
    }

    #[test]
    fn a_call_of_a_store_that_was_not_seeded_comes_from_the_recording() {
        let database = Call::Database {
            system: System::Postgres,
            sql: "SELECT 1".into(),
            params: Vec::new(),
        };
        let cache = Call::Cache {
            command: "GET".into(),
            args: vec![json!("k")],
        };
        let only_postgres = Seeded {
            sql: Some(sql(System::Postgres, "/r/pg")),
            redis_socket: None,
        };
        assert!(runs_live(Some(&only_postgres), &database));
        assert!(!runs_live(Some(&only_postgres), &cache));
        let only_redis = Seeded {
            sql: None,
            redis_socket: Some(PathBuf::from("/r/redis.sock")),
        };
        assert!(!runs_live(Some(&only_redis), &database));
        assert!(runs_live(Some(&only_redis), &cache));
    }
}
