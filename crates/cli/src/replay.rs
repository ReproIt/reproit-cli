//! Replay one capture offline: proxies with no upstream, the app from `[app] command`, the
//! recorded request, and a verdict from the shim's outcome.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reproit_engine::{Redactor, Replayer, masked_inbound};
use reproit_proxy::{HttpMode, Mode, Route};
use reproit_record::{
    Answer, CallKey, Capture, CaptureId, CaptureStatus, ErrorIdentity, Kind, Origin, Outcome,
    Protocol,
};
use serde::Serialize;
use serde_json::Value;

use crate::app::{App, Output};
use crate::appenv::{EnvMode, app_env, replay_argv, trace_env};
use crate::behavior::{self, Behavior};
use crate::project::Project;
use crate::request;
use crate::servers::{self, Running, Spec};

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

/// Reads `--answer <key> <file>` pairs as parsed answers. The key decides how the file is read.
///
/// # Errors
/// As for [`read_answers`].
pub fn load_answers(pairs: &[(String, PathBuf)]) -> Result<BTreeMap<CallKey, Answer>> {
    let parse = |(key, value): (CallKey, Value)| {
        Answer::parse(key.protocol(), &value).ok().map(|answer| (key, answer))
    };
    Ok(read_answers(pairs)?.into_iter().filter_map(parse).collect())
}

/// Reads `--answer <key> <file>` pairs as the JSON that a capture stores in `answers`. Each
/// value is checked to parse as an answer for its key.
///
/// # Errors
/// A key is not valid, a file cannot be read, or its JSON is not an answer for the key.
pub fn read_answers(pairs: &[(String, PathBuf)]) -> Result<BTreeMap<CallKey, Value>> {
    let mut answers = BTreeMap::new();
    for (key, file) in pairs {
        let key = CallKey::try_from(key.clone()).map_err(|_| {
            anyhow!("{key:?} is not a call key (<pg|redis|http|mysql|mongo|nats|amqp|kafka>:<verb>:<12 hex>)")
        })?;
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("cannot read answer file {}", file.display()))?;
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("{} is not JSON", file.display()))?;
        Answer::parse(key.protocol(), &value)
            .with_context(|| format!("{} is not an answer for {key}", file.display()))?;
        answers.insert(key, value);
    }
    Ok(answers)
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
        // that process listen, so the collision shows only when the app exits on its bind.
        if attempt < PORT_ATTEMPTS && outcome.as_ref().is_err_and(is_addr_in_use) {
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
            control: LOOPBACK_ANY,
            http: LOOPBACK_ANY,
            http_mode: HttpMode::Replay,
            upstream_tls: None,
            ca,
            routes,
            postgres: any(),
            redis: any(),
            mysql: any(),
            mongodb: any(),
            nats: any(),
            amqp: any(),
            kafka: any(),
        };
        let running = servers::start(spec, replayer.clone(), replayer.clone()).await?;
        let cfg = &project.config;
        let used = used_protocols(&capture, &answers_keys);
        let mode = EnvMode::Replay { port_env: &cfg.app.port_env, port, used: &used };
        let inherited = |name: &str| std::env::var(name).ok();
        let mut env = app_env(&mode, &running.addrs, &cfg.env, &inherited, bundle.as_deref())?;
        env.extend(trace_env(&cfg.trace, capture.is_job().then_some(&capture)));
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
        let Err(err) = self.app.wait_ready(self.port, self.ready_timeout).await else {
            return Ok(());
        };
        Err(anyhow!("{err:#}{}", self.last_output().await))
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
            outcome = self.replayer.wait_end(self.request_timeout) => Ok(Some(outcome.unwrap_or_else(
                || failed("no_response", format!("the app did not run job {name:?} in time")),
            ))),
            status = self.app.wait() => {
                let status = status?;
                match self.replayer.wait_end(END_WAIT).await {
                    Some(outcome) => Ok(Some(outcome)),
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
            .transpose()?;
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
        let unmatched_answers = self.replayer.unmatched_answers();
        Ok(Report {
            result,
            id: self.capture.id,
            name: self.capture.name,
            capture_status: self.capture.status,
            kind: self.capture.kind,
            status,
            error: outcome.and_then(|o| o.shown_error()).map(|e| mask_error(&self.redactor, e)),
            upstream_sockets,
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

/// The protocols that a replay can call: those of the capture's calls and of every answer key,
/// since a fix may add a call that only an answer supplies. An authored spec starts with no
/// calls and no record run says which backends the app reads, so it gets them all.
fn used_protocols(capture: &Capture, answers: &[CallKey]) -> Vec<Protocol> {
    if capture.origin == Origin::Authored {
        return Protocol::ALL.to_vec();
    }
    let calls = capture.boot.iter().chain(&capture.effects).chain(&capture.support);
    let mut used: Vec<Protocol> = calls.map(|e| e.call.protocol()).collect();
    used.extend(answers.iter().chain(capture.answers.keys()).map(CallKey::protocol));
    used.sort_unstable();
    used.dedup();
    used
}

/// The exception text comes from the live app, so it can hold a secret that record-time
/// redaction never saw. Text, JSON, and MCP output all print it.
fn mask_error(redactor: &Redactor, mut error: ErrorIdentity) -> ErrorIdentity {
    redactor.text(&mut error.kind);
    redactor.text(&mut error.message);
    if let Some(frame) = &mut error.frame {
        redactor.text(frame);
    }
    error
}

fn failed(kind: &str, message: String) -> Outcome {
    let error = ErrorIdentity { kind: kind.to_owned(), message, frame: None };
    Outcome::new(500, Some(error))
}

/// True when the child failed to bind the chosen replay port because another process grabbed it.
/// The texts are those of Unix, Node (`EADDRINUSE`), Rust (`AddrInUse`), and Windows (10048).
pub(crate) fn is_addr_in_use(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    ["address already in use", "addrinuse", "os error 10048", "only one usage of each socket"]
        .iter()
        .any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::is_addr_in_use;

    #[test]
    fn port_collision_texts_of_every_os_are_seen() {
        for text in [
            "Address already in use (os error 48)",
            "Error: listen EADDRINUSE: address already in use :::3000",
            "AddrInUse",
            "Only one usage of each socket address (protocol/network address/port) is normally \
             permitted. (os error 10048)",
            "[WinError 10048] Only one usage of each socket address is normally permitted",
            "bind failed (os error 10048)",
        ] {
            assert!(is_addr_in_use(&anyhow::anyhow!("{text}")), "{text}");
        }
        assert!(!is_addr_in_use(&anyhow::anyhow!("connection refused (os error 61)")));
    }
}
