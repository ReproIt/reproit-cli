//! Replay one capture offline: proxies with no upstream, the app from `[app] command`, the
//! recorded request, and a verdict from the shim's outcome.

use std::collections::BTreeMap;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reproit_engine::{Redactor, Replayer, masked_inbound};
use reproit_proxy::{HttpMode, Mode, Route};
use reproit_record::{
    Answer, CallKey, Capture, CaptureId, CaptureStatus, ErrorIdentity, Kind, Outcome,
};
use serde::Serialize;
use serde_json::Value;

use crate::app::{App, Output};
use crate::appenv::{EnvMode, app_env, mongo_db, replay_argv, trace_env, used_protocols};
use crate::behavior::{self, Behavior};
use crate::caveat::{self, DifferentFailure};
use crate::hash_seed;
use crate::portclash::{is_addr_in_use, output_is_addr_in_use};
use crate::project::Project;
use crate::request;
use crate::servers::{self, Running, Spec};
use crate::timezone;

/// How long replay waits for the shim's `end` after the response.
const END_WAIT: Duration = Duration::from_secs(2);
/// A crash closes the request socket a moment before the exit status can be read.
const EXIT_WAIT: Duration = Duration::from_millis(500);
const LOOPBACK_ANY: &str = "127.0.0.1:0";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Fixed,
    StillFails,
    Diverged,
    /// A success check still answers 2xx with no failed assert.
    Pass,
    /// A success check now fails, answers non-2xx, or fails an assert.
    Regression,
    /// Trace replay only: no request reached this service, so its failure cannot occur.
    NotCalled,
}

impl Verdict {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::StillFails => "still_fails",
            Self::Diverged => "diverged",
            Self::NotCalled => "not_called",
            Self::Pass => "pass",
            Self::Regression => "regression",
        }
    }

    #[must_use]
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Fixed | Self::NotCalled | Self::Pass => 0,
            Self::StillFails | Self::Regression => 1,
            Self::Diverged => 3,
        }
    }
}

/// One replay result, in the JSON shape of docs/protocol.md.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub result: Verdict,
    pub id: CaptureId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub capture_status: CaptureStatus,
    pub kind: Kind,
    pub status: Option<u16>,
    pub error: Option<reproit_record::ErrorIdentity>,
    pub upstream_sockets: u64,
    /// The replay failed, but not with the recorded failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub different_failure: Option<DifferentFailure>,
    /// What the result alone does not say. See `caveat.rs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diverged: Option<Value>,
    /// What differs from the recorded response and writes. See `behavior.rs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior: Option<Behavior>,
    /// See `StatsSnapshot::guessed_unbound`. `create` refuses a failure that this may explain.
    #[serde(skip)]
    pub guessed_unbound: u64,
    /// Answers that no call of the replay matched. `keep` warns about the ones it was given.
    #[serde(skip)]
    pub unmatched_answers: Vec<CallKey>,
}

impl Report {
    /// The printed answer commands load the sink capture. A kept check often has none (CI,
    /// another machine), so its commands put the answer into the kept check.
    pub(crate) fn answer_into_kept_check(&mut self) {
        let Some(diverged) = &mut self.diverged else { return };
        let from = format!("reproit {} ", self.id);
        let to = format!("reproit keep --update {} ", self.id);
        for field in ["answer", "answer_template"] {
            if let Some(command) = diverged[field].as_str() {
                diverged[field] = command.replacen(&from, &to, 1).into();
            }
        }
    }
}

/// Runs the app against `capture` and reports the verdict. With `diff`, a bug capture gets its
/// behavior diff too.
///
/// # Errors
/// The app has no command, does not start, or does not answer and the shim sent no outcome.
pub async fn replay(
    project: &Project,
    capture: Capture,
    answers: BTreeMap<CallKey, Answer>,
    diff: bool,
) -> Result<Report> {
    const PORT_ATTEMPTS: usize = 3;
    for attempt in 1..=PORT_ATTEMPTS {
        let port = servers::free_ports(1)?[0];
        let mut service =
            Service::start(project, capture.clone(), answers.clone(), Arc::new([]), port).await?;
        service.diff = diff;
        let outcome = match service.ready().await {
            Ok(()) => service.drive().await,
            Err(err) => Err(err),
        };
        // Another process can take the free port before the app binds it. Readiness then sees
        // that process listen, and the request may get its answer, so the collision shows only
        // in the app's exit and output.
        if attempt < PORT_ATTEMPTS
            && (outcome.as_ref().is_err_and(is_addr_in_use) || service.lost_port_race().await)
        {
            let _ = service.finish(outcome).await;
            continue;
        }
        return service.finish(outcome).await;
    }
    unreachable!()
}

/// One app under replay: its proxies with no upstream, its replayer, and the app process.
pub struct Service {
    pub capture: Capture,
    /// Diff a bug capture too. A success capture with a recorded response is always diffed.
    pub diff: bool,
    ignore_fields: Vec<String>,
    /// Calls to other services of a trace go live to them and never reach the replayer, so the
    /// count of served calls says nothing there.
    routed: bool,
    replayer: Arc<Replayer>,
    redactor: Redactor,
    running: Running,
    app: App,
    port: u16,
    port_env: String,
    ready_timeout: Duration,
    request_timeout: Duration,
}

impl Service {
    /// Starts the proxies and the app on `port`. `routes` send calls to other services of a
    /// trace live to their apps.
    ///
    /// # Errors
    /// A listener cannot bind, the CA does not load, or the app does not start.
    pub async fn start(
        project: &Project,
        capture: Capture,
        answers: BTreeMap<CallKey, Answer>,
        routes: Arc<[Route]>,
        port: u16,
    ) -> Result<Self> {
        let (ca, bundle) = project.interception()?.map_or((None, None), |(ca, b)| (Some(ca), b));
        let answers_keys: Vec<CallKey> = answers.keys().cloned().collect();
        let replayer = Replayer::new(capture.clone(), answers);
        let other_services = !routes.is_empty();
        let any = || Some((LOOPBACK_ANY, Mode::Replay));
        let spec = Spec {
            env: &project.config.env,
            control: LOOPBACK_ANY,
            http: LOOPBACK_ANY,
            http_mode: HttpMode::Replay,
            upstream_tls: None,
            ca,
            routes,
            postgres: any(),
            redis: any(),
            mysql: any(),
            mssql: any(),
            mongodb: any(),
            nats: any(),
            amqp: any(),
            kafka: any(),
        };
        let running = servers::start(spec, replayer.clone(), replayer.clone()).await?;
        let cfg = &project.config;
        let used = used_protocols(&capture, &answers_keys);
        let mongo_db = mongo_db(&capture);
        let mode = EnvMode::Replay {
            port_env: &cfg.app.port_env,
            port,
            used: &used,
            recorded: capture.backend_env.as_ref(),
            mongo_db: mongo_db.as_deref(),
        };
        let inherited = |name: &str| std::env::var(name).ok();
        let mut env = app_env(&mode, &running.addrs, &cfg.env, &inherited, bundle.as_deref())?;
        env.set.extend(trace_env(&cfg.trace, capture.is_job().then_some(&capture)));
        env.set.extend(timezone::replay_env(capture.timezone.as_deref()));
        env.set.extend(capture.python_hash_seed.map(hash_seed::env));
        let out = if cfg.app.debug { Output::Terminal } else { Output::Stderr };
        let argv = replay_argv(&cfg.app.command, &cfg.app.port_env, port);
        let app = App::spawn(&argv, &project.root, &env, out)?;
        let ready_timeout = Duration::from_millis(cfg.app.ready_timeout_ms);
        let request_timeout = Duration::from_millis(cfg.app.request_timeout_ms);
        let redactor = project.redactor();
        let ignore_fields = cfg.check.ignore_response_fields.clone();
        Ok(Self {
            capture,
            diff: false,
            ignore_fields,
            routed: other_services,
            replayer,
            redactor,
            running,
            app,
            port,
            port_env: cfg.app.port_env.clone(),
            ready_timeout,
            request_timeout,
        })
    }

    /// Waits until the app listens. A job has no port to wait for.
    ///
    /// # Errors
    /// The app exits or does not listen in `[app] ready_timeout_ms`.
    pub async fn ready(&mut self) -> Result<()> {
        if self.capture.is_job() {
            return Ok(());
        }
        let ready = self.app.wait_ready(self.port, &self.port_env, self.ready_timeout).await;
        let Err(err) = ready else {
            return Ok(());
        };
        Err(anyhow!("{err:#}{}", self.last_output().await))
    }

    /// True when the app exited on a failed bind of its port. Whatever answered the request
    /// then was another process, so the outcome says nothing about the capture. A crash for any
    /// other reason stays the verdict. The bind error can print before the exit, so the app gets
    /// `PORT_RACE_GRACE` to exit once its output names one. Other replays never wait.
    pub(crate) async fn lost_port_race(&mut self) -> bool {
        const PORT_RACE_GRACE: Duration = Duration::from_secs(2);
        if self.capture.is_job() {
            return false;
        }
        let grace = if output_is_addr_in_use(&self.app.output_so_far()) {
            PORT_RACE_GRACE
        } else {
            Duration::ZERO
        };
        if !matches!(self.app.exit_within(grace).await, Ok(Some(s)) if !s.success()) {
            return false;
        }
        // The error text keeps only the last lines, and Node ends its bind error with the
        // fields of the error object, so the whole kept output is searched.
        let _ = self.app.tail().await;
        output_is_addr_in_use(&self.app.output_so_far())
    }

    /// The redacted tail of the app's output, which often names the cause of a crash.
    async fn last_output(&mut self) -> String {
        let mut tail = self.app.tail().await;
        self.redactor.text(&mut tail);
        if tail.is_empty() { tail } else { format!("\n  app output:\n    {tail}") }
    }

    /// The app ended before it answered. A process-crashed capture reproduces that crash, so
    /// the crash is the verdict. Any other capture was never served, so the app failed to start
    /// or to run its config, which is an error and not a bug verdict.
    async fn exited(&mut self, status: ExitStatus) -> Result<Outcome> {
        let output = self.last_output().await;
        let message = format!("the app exited before it answered ({status}){output}");
        if self.capture.status == CaptureStatus::ProcessCrashed {
            return Ok(failed("app_exited", message));
        }
        bail!("{message}")
    }

    /// Sends the recorded request, or waits for the job, and returns the outcome.
    ///
    /// # Errors
    /// The request fails and no outcome or divergence explains it.
    pub async fn drive(&mut self) -> Result<Option<Outcome>> {
        if self.capture.is_job() {
            return self.drive_job().await;
        }
        let (capture, timeout) = (&self.capture, self.request_timeout);
        let sent = tokio::select! {
            // An answer that came in just before the exit still counts as the answer.
            biased;
            sent = request::send(&capture.request, &capture.op_id, self.port, timeout) => sent,
            status = self.app.wait() => return self.exited(status?).await.map(Some),
        };
        if sent.is_err()
            && let Ok(status) = tokio::time::timeout(EXIT_WAIT, self.app.wait()).await
        {
            return self.exited(status?).await.map(Some);
        }
        if let Some(outcome) = self.replayer.wait_end(END_WAIT).await {
            return Ok(Some(outcome));
        }
        match sent {
            Ok(status) => Ok(Some(Outcome::new(status, None))),
            // A divergence can make the app drop the request, which is still a verdict.
            Err(_) if self.replayer.divergence().is_some() => Ok(None),
            // The recorded request got no answer either, so no answer is the same failure.
            Err(err) if self.capture.status == CaptureStatus::ProcessCrashed => {
                Ok(Some(failed("no_response", format!("{err:#}"))))
            }
            Err(err) => Err(err),
        }
    }

    /// A job sends `end` without waiting, so an app that exits right after it still counts.
    async fn drive_job(&mut self) -> Result<Option<Outcome>> {
        let name = self.capture.job_name().unwrap_or_default().to_owned();
        tokio::select! {
            biased;
            outcome = self.replayer.wait_end(self.request_timeout) => match outcome {
                None if !self.replayer.started() => Err(never_ran(&name, "in time")),
                None => {
                    let message = format!("job {name:?} did not end in time");
                    Ok(Some(failed("no_response", message)))
                }
                ended => Ok(ended),
            },
            status = self.app.wait() => {
                let status = status?;
                match self.replayer.wait_end(END_WAIT).await {
                    Some(outcome) => Ok(Some(outcome)),
                    // An exit before the job says nothing about the job, also for a crash capture.
                    None if !self.replayer.started() => {
                        let output = self.last_output().await;
                        let why = format!("before it exited ({status}){output}");
                        Err(never_ran(&name, &why))
                    }
                    None => self.exited(status).await.map(Some),
                }
            }
        }
    }

    /// The outcome of a hop that another service called, if one came.
    pub async fn hop_outcome(&self) -> Option<Outcome> {
        self.replayer.wait_end(END_WAIT).await
    }

    /// Stops the app and the proxies and gives the verdict. `None` with no divergence means that
    /// no request reached the app, which only a trace hop allows.
    ///
    /// # Errors
    /// `outcome` is an error, or a divergence cannot be encoded.
    pub async fn finish(self, outcome: Result<Option<Outcome>>) -> Result<Report> {
        self.app.kill().await;
        let (upstream_sockets, guessed_unbound) =
            (self.running.upstream_sockets(), self.running.guessed_unbound());
        drop(self.running);
        // A divergence that kills the app is the cause of its exit, so it stays the verdict and
        // keeps its call key. Without one, the failure to answer is an error.
        let outcome = match outcome {
            Err(_) if self.replayer.divergence().is_some() => None,
            other => other?,
        };
        // Masked here, before the report exists, so text, JSON, and MCP output all get it.
        let diverged = self
            .replayer
            .divergence()
            .map(|d| d.masked(&self.redactor))
            .map(|d| serde_json::to_value(d).context("cannot encode the divergence"))
            .transpose()?
            .map(|d| timezone::with_hint(d, &self.capture));
        // A crash capture is fixed only by a real answer, so it needs a 2xx status. So does a
        // success check, which must keep its happy path.
        let success = self.capture.kind == Kind::Success;
        let strict = success || self.capture.status == CaptureStatus::ProcessCrashed;
        let fails = |o: &Outcome| o.is_failure() || (strict && !(200..300).contains(&o.status));
        if let (None, Some(o)) = (&diverged, &outcome)
            && !fails(o)
        {
            refuse_unjudged(&self.capture, &self.replayer, self.routed, o)?;
        }
        let diffed = self.diff || (success && self.capture.outcome.response.is_some());
        let behavior = match (&diverged, &outcome) {
            (None, Some(o)) if diffed => {
                let unused = self.replayer.unused_effects();
                behavior::diff(&self.capture, o, unused, &self.ignore_fields, &self.redactor)
            }
            _ => None,
        };
        let result = match (&diverged, &outcome) {
            (Some(_), _) => Verdict::Diverged,
            (None, Some(o)) if fails(o) && success => Verdict::Regression,
            (None, Some(_)) if success && behavior.is_some() => Verdict::Regression,
            (None, Some(o)) if fails(o) => Verdict::StillFails,
            (None, Some(_)) if success => Verdict::Pass,
            (None, Some(_)) => Verdict::Fixed,
            (None, None) => Verdict::NotCalled,
        };
        let status = outcome.as_ref().map(|o| o.status);
        let mask = |error| caveat::mask_error(&self.redactor, error);
        let different_failure = outcome
            .as_ref()
            .filter(|_| result == Verdict::StillFails)
            .and_then(|o| caveat::different_failure(&self.capture, o, mask));
        let recorded = self.capture.outcome.status;
        let refused = status.filter(|s| caveat::is_new_client_error(result, recorded, Some(*s)));
        let warning = caveat::warning(different_failure.as_ref(), refused);
        let unmatched_answers = self.replayer.unmatched_answers();
        Ok(Report {
            result,
            id: self.capture.id,
            name: self.capture.name,
            capture_status: self.capture.status,
            kind: self.capture.kind,
            status,
            error: outcome.and_then(|o| o.shown_error()).map(mask),
            upstream_sockets,
            different_failure,
            warning,
            diverged,
            behavior,
            guessed_unbound,
            unmatched_answers,
        })
    }
}

/// Refuses a verdict that the replay cannot support. The app answered a non-failure, but
/// the request may never have reached the failing code.
fn refuse_unjudged(
    capture: &Capture,
    replayer: &Replayer,
    routed: bool,
    outcome: &Outcome,
) -> Result<()> {
    let id = &capture.id;
    let status = outcome.status;
    // A request without its secrets that the app refuses proves nothing about the fix.
    if matches!(status, 401 | 403) && masked_inbound(capture) {
        bail!(
            "{id}: the app answered {status} to the replayed request, whose secrets were \
             redacted at record time, so replay cannot judge the fix. Wrap the token check in \
             the shim verify-auth hook, or record with `[redact] inbound = false`"
        );
    }
    // A fix that skips some recorded calls on purpose still used others. Only an app that
    // made none of them answered before it reached the code that failed. An answer counts as
    // a served call, and a success check is judged by its own diff.
    let recorded = capture.effects.len();
    let early = (200..400).contains(&status) && capture.kind != Kind::Success;
    if early && !routed && recorded > 0 && replayer.calls_served() == 0 {
        bail!(
            "{id}: the app answered {status} without making any of the {recorded} recorded \
             calls, so the replayed request probably never reached the failing code and \
             replay cannot judge the fix. Redacted inbound data (a cookie or a token) or \
             state from an earlier request (a session or an OAuth state held in memory) can \
             cause this. Record with `[redact] inbound = false`, or seed the state in the \
             app when `REPROIT_MODE` is `replay`"
        );
    }
    Ok(())
}

/// The app never started the recorded job, so replay has no verdict on it.
fn never_ran(name: &str, why: &str) -> anyhow::Error {
    anyhow!(
        "the app did not run job {name:?} {why}. No queue delivers it in replay: register the \
         job, then call the SDK's replay-jobs function before the consumer starts \
         (see docs/sdks.md#background-jobs)"
    )
}

fn failed(kind: &str, message: String) -> Outcome {
    let error = ErrorIdentity { kind: kind.to_owned(), message, frame: None };
    Outcome::new(500, Some(error))
}
