//! Jobs (ops without an inbound HTTP request) and forced captures.

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};

use futures::FutureExt as _;
use serde::{Deserialize as _, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::client::{Client, TOO_LARGE, UNREADABLE, skip_frame};
use crate::layer::{MAX_BODY, NO_REPLAY_DATA, Open, begin, panic_identity};
use crate::op::{Mode, OP, Op, new_id};
use crate::snapshot::{self, Unrecorded};

/// Replay reads the payload with `serde_json`, which stops at 127 levels.
const MAX_PAYLOAD_DEPTH: usize = 127;
/// Only the stack limits the depth of a result, which no reader parses as a tree.
const MAX_RESULT_DEPTH: usize = 1_000;

/// What the queue says about a message, such as its ID and attempt.
pub type JobMeta = BTreeMap<String, String>;

/// Runs `f(payload)` as the op of a job, for example a queue message or a cron run. An `Err`
/// ends the op with status 500, the type name of `E` as `kind`, and its `Display` as `message`.
/// The result is not sent to the engine, because `R` need not serialize. Use [`job`] for that.
///
/// # Errors
/// The error of `f`, unchanged.
/// # Panics
/// The panic of `f`, unchanged. In the replay of this job, also when the engine sends no ticks
/// or no payload of type `T`.
pub async fn run_op<T, R, E, F, Fut>(name: &str, payload: T, f: F) -> Result<R, E>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<R, E>>,
    E: std::fmt::Display,
{
    let text = snapshot::text(&payload, MAX_PAYLOAD_DEPTH);
    let run = open(name, text, &JobMeta::new()).await.unwrap_or_else(|why| fail(name, &why));
    let Some(run) = run else { return f(payload).await };
    let payload = match run.mode {
        Mode::Record => payload,
        Mode::Replay => run.recorded().unwrap_or_else(|why| fail(name, &why)).0,
    };
    let (out, _) = run.close(async move { f(payload).await }, |_| None).await;
    out.unwrap_or_else(|panic| resume_unwind(panic))
}

/// A named job handler. [`job`] makes it. Share it between tasks with an `Arc`.
pub struct Job<T, F> {
    name: String,
    handler: F,
    payload: PhantomData<fn(T)>,
}

/// Registers `handler` as the job `name`. Keep the returned [`Job`]: it is the registration.
pub fn job<T, R, E, F, Fut>(name: impl Into<String>, handler: F) -> Job<T, F>
where
    T: Serialize + DeserializeOwned,
    R: Serialize,
    E: std::fmt::Display,
    F: Fn(T, JobMeta) -> Fut,
    Fut: Future<Output = Result<R, E>>,
{
    Job { name: name.into(), handler, payload: PhantomData }
}

impl<T, F, R, E, Fut> Job<T, F>
where
    T: Serialize + DeserializeOwned,
    R: Serialize,
    E: std::fmt::Display,
    F: Fn(T, JobMeta) -> Fut,
    Fut: Future<Output = Result<R, E>>,
{
    /// Runs the handler as one op with `payload` and `metadata`, for example
    /// `job.run(order, [("id", "7")])`. An `Err` ends the op as in [`run_op`].
    ///
    /// # Errors
    /// The error of the handler, unchanged, so the queue can retry.
    /// # Panics
    /// As [`run_op`].
    pub async fn run<'m>(
        &self,
        payload: T,
        metadata: impl AsRef<[(&'m str, &'m str)]>,
    ) -> Result<R, E> {
        let pairs = metadata.as_ref().iter();
        let meta: JobMeta = pairs.map(|&(k, v)| (k.to_owned(), v.to_owned())).collect();
        let text = snapshot::text(&payload, MAX_PAYLOAD_DEPTH);
        let run = open(&self.name, text, &meta).await;
        let run = run.unwrap_or_else(|why| fail(&self.name, &why));
        let Some(run) = run else { return (self.handler)(payload, meta).await };
        let (payload, meta) = match run.mode {
            Mode::Record => (payload, meta),
            Mode::Replay => run.recorded().unwrap_or_else(|why| fail(&self.name, &why)),
        };
        let work = async move { (self.handler)(payload, meta).await };
        let (out, _) = run.close(work, encode).await;
        out.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Call it once per job, after the registration and before the queue consumer starts.
    /// In the replay of this job it runs the handler with the recorded payload and metadata,
    /// then exits the process: code 0 when the engine has the outcome, also a failed one, and
    /// code 1 when the replay cannot run. In every other case it does nothing. A queue has
    /// nothing to deliver offline, so the replay cannot wait for the consumer.
    pub async fn replay(&self) {
        let replay = active().is_some_and(|client| client.mode == Mode::Replay);
        if !replay || !is_replayed(&self.name) {
            return;
        }
        let why = match open(&self.name, Err(Unrecorded::NotJson), &JobMeta::new()).await {
            // An earlier `run` of this job was the replay.
            Ok(None) => return,
            Ok(Some(run)) => match run.recorded() {
                Ok((payload, meta)) => {
                    let work = async move { (self.handler)(payload, meta).await };
                    if run.close(work, encode).await.1 {
                        std::process::exit(0);
                    }
                    "the engine did not acknowledge the end".to_owned()
                }
                Err(why) => why,
            },
            Err(why) => why,
        };
        eprintln!("reproit: replay of job {}: {why}", self.name);
        std::process::exit(1);
    }
}

/// A result that does not serialize, or is too large, is left out. The job does not fail.
fn encode<R: Serialize>(result: &R) -> Option<String> {
    let text = snapshot::text(result, MAX_RESULT_DEPTH);
    let text = text.map_err(|why| snapshot::warn("a job result", &why)).ok();
    text.filter(|text| text.len() <= MAX_BODY)
}

/// Replay fails closed: a live payload would give a verdict about something else.
fn fail(name: &str, why: &str) -> ! {
    panic!("reproit: replay of job {name}: {why}")
}

fn active() -> Option<Arc<Client>> {
    static ACTIVE: OnceLock<Option<Arc<Client>>> = OnceLock::new();
    ACTIVE.get_or_init(|| crate::ReproitLayer::from_env().active).clone()
}

fn is_replayed(name: &str) -> bool {
    std::env::var("REPROIT_REPLAY_JOB").is_ok_and(|job| job == name)
}

/// A job that has sent `start`.
struct Run {
    open: Open,
    mode: Mode,
    reply: Value,
}

/// Sends `start`. `Ok(None)` means that the handler runs without Repro It. `Err` says why the
/// replayed job cannot run.
async fn open(
    name: &str,
    text: Result<String, Unrecorded>,
    meta: &JobMeta,
) -> Result<Option<Run>, String> {
    // Replay runs only the first call of the recorded job as the op.
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    let Some(client) = active() else { return Ok(None) };
    let Some(permit) = client.admit() else { return Ok(None) };
    let mode = client.mode;
    let link = Op::with(|op| (op.trace.clone(), Some(op.id.clone())));
    let target = format!("/{name}");
    let request = |text| {
        let headers: Vec<_> = meta.iter().collect();
        json!({"t": "start", "req": {"method": "JOB", "target": target, "headers": headers,
                                     "body": {"text": text}}})
    };
    let (id, frame) = match mode {
        Mode::Record => {
            let meta_bytes: usize = meta.iter().map(|(k, v)| k.len() + v.len()).sum();
            if let Err(why) = &text {
                snapshot::warn(&format!("the payload of job {name:?}"), why);
            }
            let frame = match text {
                Ok(text) if text.len() + meta_bytes <= MAX_BODY => request(text),
                // The op around a job that cannot be recorded keeps its calls.
                _ if link.is_some() => return Ok(None),
                Ok(_) => skip_frame(&target, TOO_LARGE),
                Err(_) => skip_frame(&target, UNREADABLE),
            };
            (new_id(16), frame)
        }
        Mode::Replay => {
            if !is_replayed(name) || CLAIMED.swap(true, SeqCst) {
                return Ok(None);
            }
            // The engine does not read this request: it has the recorded one.
            (std::env::var("REPROIT_REPLAY_OP").ok(), request("null".to_owned()))
        }
    };
    let link = link.or_else(|| Some((new_id(32)?, None)));
    let started = match (id, link) {
        (Some(id), Some((trace, parent))) => {
            let why = "the job was dropped before it ended, for example by a timeout";
            let dropped = (500, json!({"kind": "cancelled", "message": why, "frame": null}));
            begin(&client, permit, (id, trace, parent), frame, Some(dropped)).await
        }
        _ => None,
    };
    match started {
        Some((open, reply)) => Ok(Some(Run { open, mode, reply })),
        None if mode == Mode::Record => Ok(None),
        None => Err(NO_REPLAY_DATA.to_owned()),
    }
}

impl Run {
    /// The recorded payload and metadata from the `ticks` reply.
    fn recorded<T: DeserializeOwned>(&self) -> Result<(T, JobMeta), String> {
        let text = self.reply["payload"]["text"].as_str().unwrap_or_default();
        let payload = serde_json::from_str(text).map_err(|e| format!("bad payload: {e}"))?;
        let pairs = Option::<Vec<(String, String)>>::deserialize(&self.reply["metadata"]);
        let pairs = pairs.map_err(|e| format!("bad metadata: {e}"))?;
        Ok((payload, pairs.unwrap_or_default().into_iter().collect()))
    }

    /// Runs `work` as the op and sends `end`. Returns the result or the panic of `work`, and
    /// whether the engine has the outcome, which only replay waits for.
    async fn close<R, E: std::fmt::Display>(
        self,
        work: impl Future<Output = Result<R, E>>,
        encode: fn(&R) -> Option<String>,
    ) -> (std::thread::Result<Result<R, E>>, bool) {
        let replay = self.mode == Mode::Replay;
        let guarded = AssertUnwindSafe(work).catch_unwind();
        let out = OP.scope(self.open.op.clone(), guarded).await;
        let want = replay || self.reply["capture_response"] == true;
        let (status, error, response) = match &out {
            Ok(Ok(result)) => {
                let text = want.then(|| encode(result)).flatten();
                let response =
                    text.map(|t| json!({"status": 200, "headers": [], "body": {"text": t}}));
                (200, Value::Null, response)
            }
            Ok(Err(e)) => {
                let kind = std::any::type_name::<E>();
                let message = snapshot::guarded(|| e.to_string())
                    .unwrap_or_else(|| "the Display of the error panicked".to_owned());
                (500, json!({"kind": kind, "message": message, "frame": null}), None)
            }
            Err(_) => (500, panic_identity(), None),
        };
        let acked = self.open.finish((status, error, response), replay).await;
        (out, acked)
    }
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
