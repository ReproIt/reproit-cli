//! Replay one capture offline: proxies with no upstream, the app from `[app] command`, the
//! recorded request, and a verdict from the shim's outcome.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reproit_engine::Replayer;
use reproit_proxy::{HttpMode, Mode};
use reproit_record::{Answer, CallKey, Capture, CaptureId, CaptureStatus, ErrorIdentity, Outcome};
use serde::Serialize;
use serde_json::Value;

use crate::app::{App, Output};
use crate::appenv::{EnvMode, app_env};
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
}

impl Verdict {
    #[must_use]
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Fixed => 0,
            Self::StillFails => 1,
            Self::Diverged => 3,
        }
    }
}

/// One replay result, in the JSON shape of docs/protocol.md.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub result: Verdict,
    pub id: CaptureId,
    pub capture_status: CaptureStatus,
    pub status: Option<u16>,
    pub error: Option<reproit_record::ErrorIdentity>,
    pub upstream_sockets: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diverged: Option<Value>,
}

/// Reads `--answer <key> <file>` pairs. The key decides how the file is read.
///
/// # Errors
/// A key is not valid, a file cannot be read, or its JSON is not an answer for the key.
pub fn load_answers(pairs: &[(String, PathBuf)]) -> Result<BTreeMap<CallKey, Answer>> {
    let mut answers = BTreeMap::new();
    for (key, file) in pairs {
        let key = CallKey::try_from(key.clone()).map_err(|_| {
            anyhow!("{key:?} is not a call key (<pg|redis|http|mysql|mongo>:<verb>:<12 hex>)")
        })?;
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("cannot read answer file {}", file.display()))?;
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("{} is not JSON", file.display()))?;
        let answer = Answer::parse(key.protocol(), &value)
            .with_context(|| format!("{} is not an answer for {key}", file.display()))?;
        answers.insert(key, answer);
    }
    Ok(answers)
}

/// Runs the app against `capture` and reports the verdict.
///
/// # Errors
/// The app has no command, does not start, or does not answer and the shim sent no outcome.
pub async fn replay(
    project: &Project,
    capture: Capture,
    answers: BTreeMap<CallKey, Answer>,
) -> Result<Report> {
    let ca = project.ca()?;
    let bundle = project.ca_bundle();
    let bundle = (ca.is_some() && bundle.is_file()).then_some(bundle);
    let replayer = Replayer::new(capture.clone(), answers);
    let spec = Spec {
        control: LOOPBACK_ANY,
        http: LOOPBACK_ANY,
        http_mode: HttpMode::Replay,
        ca,
        postgres: Some((LOOPBACK_ANY, Mode::Replay)),
        redis: Some((LOOPBACK_ANY, Mode::Replay)),
        mysql: Some((LOOPBACK_ANY, Mode::Replay)),
        mongodb: Some((LOOPBACK_ANY, Mode::Replay)),
    };
    let running = servers::start(spec, replayer.clone(), replayer.clone()).await?;
    let outcome = run_app(project, &capture, &replayer, &running, bundle.as_deref()).await;
    finish(&capture, outcome, &replayer, running)
}

/// Starts the app, drives the request, and always kills the app's process group.
async fn run_app(
    project: &Project,
    capture: &Capture,
    replayer: &Arc<Replayer>,
    running: &Running,
    bundle: Option<&Path>,
) -> Result<Option<Outcome>> {
    let port = free_port()?;
    let app_cfg = &project.config.app;
    let mode = EnvMode::Replay { port_env: &app_cfg.port_env, port };
    let inherited = |name: &str| std::env::var(name).ok();
    let env = app_env(&mode, &running.addrs, &project.config.env, &inherited, bundle)?;
    let mut app = App::spawn(&app_cfg.command, &project.root, &env, Output::Stderr)?;
    let outcome = drive(&mut app, project, capture, replayer, port).await;
    app.kill().await;
    outcome
}

async fn drive(
    app: &mut App,
    project: &Project,
    capture: &Capture,
    replayer: &Arc<Replayer>,
    port: u16,
) -> Result<Option<Outcome>> {
    let app_cfg = &project.config.app;
    app.wait_ready(port, Duration::from_millis(app_cfg.ready_timeout_ms)).await?;
    let timeout = Duration::from_millis(app_cfg.request_timeout_ms);
    let sent = tokio::select! {
        // An answer that came in just before the exit still counts as the answer.
        biased;
        sent = request::send(&capture.request, &capture.op_id, port, timeout) => sent,
        status = app.wait() => return Ok(Some(app_exited(status?))),
    };
    if sent.is_err()
        && let Ok(status) = tokio::time::timeout(EXIT_WAIT, app.wait()).await
    {
        return Ok(Some(app_exited(status?)));
    }
    if let Some(outcome) = replayer.wait_end(END_WAIT).await {
        return Ok(Some(outcome));
    }
    match sent {
        Ok(status) => Ok(Some(Outcome { status, error: None })),
        // A divergence can make the app drop the request, which is still a verdict.
        Err(_) if replayer.divergence().is_some() => Ok(None),
        // The recorded request got no answer either, so no answer is the same failure.
        Err(err) if capture.status == CaptureStatus::ProcessCrashed => {
            Ok(Some(failed("no_response", format!("{err:#}"))))
        }
        Err(err) => Err(err),
    }
}

/// The app ended before it answered: the same kind of failure as a crash.
fn app_exited(status: ExitStatus) -> Outcome {
    failed("app_exited", format!("the app exited before it answered ({status})"))
}

fn failed(kind: &str, message: String) -> Outcome {
    let error = ErrorIdentity { kind: kind.to_owned(), message, frame: None };
    Outcome { status: 500, error: Some(error) }
}

fn finish(
    capture: &Capture,
    outcome: Result<Option<Outcome>>,
    replayer: &Replayer,
    running: Running,
) -> Result<Report> {
    let upstream_sockets = running.upstream_sockets();
    running.stop();
    let outcome = outcome?;
    let diverged = replayer
        .divergence()
        .map(|d| serde_json::to_value(d).context("cannot encode the divergence"))
        .transpose()?;
    // A crash capture is fixed only by a real answer, so it needs a 2xx status.
    let crashed = capture.status == CaptureStatus::ProcessCrashed;
    let fails = |o: &Outcome| o.is_failure() || (crashed && !(200..300).contains(&o.status));
    let result = match (&diverged, &outcome) {
        (Some(_), _) => Verdict::Diverged,
        (None, Some(o)) if fails(o) => Verdict::StillFails,
        (None, Some(_)) => Verdict::Fixed,
        (None, None) => unreachable_outcome()?,
    };
    Ok(Report {
        result,
        id: capture.id.clone(),
        capture_status: capture.status,
        status: outcome.as_ref().map(|o| o.status),
        error: outcome.and_then(|o| o.error),
        upstream_sockets,
        diverged,
    })
}

fn unreachable_outcome() -> Result<Verdict> {
    Err(anyhow!("the app sent no response and replay saw no divergence"))
}

fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(LOOPBACK_ANY).context("no free port")?;
    Ok(listener.local_addr()?.port())
}
