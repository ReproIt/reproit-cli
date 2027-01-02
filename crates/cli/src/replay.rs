//! Replay one capture offline: proxies with no upstream, the app from `[app] command`, the
//! recorded request, and a verdict from the shim's outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reproit_engine::{Control, Hider, QueueHub, Replayer, has_unreadable, message_strings};
use reproit_proxy::{HttpMode, Hub, Mode, Route};
use reproit_record::{Answer, CallKey, Capture, CaptureStatus, Outcome, Protocol};

use crate::app::{App, Output};
use crate::app_ports::lease_ports;
use crate::appenv::{
    Addrs, AppEnv, EnvMode, app_env, calls_of, cover_files, cover_recorded, mongo_db,
    postgres_proxy_env, redis_proxy_env, replay_argv, trace_env, used_protocols,
};
use crate::dotenv;
use crate::envfile;
use crate::hash_seed;
use crate::judge::{self, Judge};
use crate::last_replay;
use crate::pairs;
use crate::portclash::{is_addr_in_use, output_is_addr_in_use};
use crate::project::Project;
use crate::proof::{self, Proof};
use crate::queues::{self, StandIns};
use crate::request;
use crate::servers::{self, ANY_PORT, Running, Spec};
use crate::show;
use crate::timezone;
pub use crate::verdict::{Report, Verdict};

/// How long replay waits for the shim's `end` after the response.
pub(crate) const END_WAIT: Duration = Duration::from_secs(2);
/// A crash closes the request socket a moment before the exit status can be read.
pub(crate) const EXIT_WAIT: Duration = Duration::from_millis(500);
/// Tells an SDK that the process serves many recorded requests. An SDK that can fork then runs
/// each one in a child, so that it starts in the state of a new process.
const WARM_ENV: &str = "REPROIT_WARM";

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
    warn_unsaved(last_replay::forget(project));
    let hider = hider(project, &capture);
    for attempt in 1..=PORT_ATTEMPTS {
        // Held until the app of this attempt has ended.
        let lease = lease_ports(1)?.remove(0);
        let port = lease.number();
        let run = (capture.clone(), answers.clone(), Arc::clone(&hider));
        let mut service = Service::start(project, run, Arc::new([]), port).await?;
        service.judge.diff = diff;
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
        let report = service.finish(outcome).await?;
        warn_unsaved(report.structure.save(project));
        save_proof(project, &report);
        return Ok(report);
    }
    unreachable!()
}

/// The secrets of `capture` that `reproit show` hides, and those that its stores still hold.
#[must_use]
pub fn secrets(project: &Project, capture: &Capture) -> BTreeSet<String> {
    show::secrets(capture.clone(), &project.redactor())
}

/// Hides the secrets of `capture` in its report and in the output of its app.
pub(crate) fn hider(project: &Project, capture: &Capture) -> Arc<Hider> {
    let hider = Hider::new(&project.redactor(), &secrets(project, capture));
    Arc::new(hider.printing_none_of(&message_strings(capture)).blind(has_unreadable(capture)))
}

/// What answers the calls of the app from `capture`.
pub(crate) fn targets(
    project: &Project,
    capture: Capture,
    answers: BTreeMap<CallKey, Answer>,
) -> (Arc<Replayer>, Arc<QueueHub>) {
    let replayer = if project.portable {
        Replayer::portable(capture, answers)
    } else {
        Replayer::new(capture, answers)
    };
    let queue = QueueHub::new(Arc::clone(&replayer));
    (replayer, queue)
}

/// Keeps the proof of a run that reproduced a masked capture. Without it, a later fix that
/// answers with a `4xx` gets no verdict, so a failed write is printed.
pub(crate) fn save_proof(project: &Project, report: &Report) {
    if report.reproduced
        && let Err(err) = proof::record(project, &report.proof.fingerprint)
    {
        eprintln!("reproit: warning: the next replay does not know this result: {err:#}");
    }
}

/// The saved structure only helps a bug report, so a read-only folder must not fail the replay.
fn warn_unsaved(saved: Result<()>) {
    if let Err(err) = saved {
        eprintln!("reproit: warning: `reproit bugreport` cannot show this replay: {err:#}");
    }
}

/// What one app replays, with the answers of the user, and what its output must not show.
pub type Run = (Capture, BTreeMap<CallKey, Answer>, Arc<Hider>);

/// One app under replay: its proxies with no upstream, its replayer, and the app process.
pub struct Service {
    judge: Judge,
    running: Running,
    app: App,
    port: u16,
    port_env: String,
    ready_timeout: Duration,
    request_timeout: Duration,
}

impl Service {
    /// Starts the proxies and the app on `port`. No output of the app or of the replay shows what
    /// the `Hider` knows. `routes` send calls to other services of a
    /// trace live to their apps.
    ///
    /// # Errors
    /// A listener cannot bind, the CA does not load, or the app does not start.
    pub async fn start(
        project: &Project,
        (capture, answers, hider): Run,
        routes: Arc<[Route]>,
        port: u16,
    ) -> Result<Self> {
        let answers_keys: Vec<CallKey> = answers.keys().cloned().collect();
        let proof = Proof::of(project, &capture, answers.is_empty());
        let (replayer, queue) = targets(project, capture.clone(), answers);
        let other_services = !routes.is_empty();
        let cfg = &project.config;
        let used = used_protocols(&capture, &answers_keys);
        let redis_called = calls_of(&capture, &answers_keys).contains(&Protocol::Redis);
        let launched = Launch {
            hub: replayer.clone(),
            control: replayer.clone(),
            queue: queue.clone(),
            routes,
            used: (&used, redis_called),
            port,
            output: if cfg.app.debug {
                Output::Terminal
            } else {
                Output::Stderr(Arc::clone(&hider))
            },
            warm: false,
        };
        let (running, app, queue_vars) = launch(project, &capture, launched).await?;
        let ready_timeout = Duration::from_millis(cfg.app.ready_timeout_ms);
        let request_timeout = Duration::from_millis(cfg.app.request_timeout_ms);
        let judge = Judge {
            capture,
            diff: false,
            ignore_fields: cfg.check.ignore_response_fields.clone(),
            routed: other_services,
            replayer,
            queue,
            queue_vars,
            hider,
            proof,
        };
        Ok(Self {
            judge,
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
        if self.judge.capture.is_job() {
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
        if self.judge.capture.is_job() {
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
        self.judge.hider.text(&mut tail);
        if tail.is_empty() { tail } else { format!("\n  app output:\n    {tail}") }
    }

    /// The app ended before it answered. A process-crashed capture reproduces that crash, so
    /// the crash is the verdict. Any other capture was never served, so the app failed to start
    /// or to run its config, which is an error and not a bug verdict.
    async fn exited(&mut self, status: ExitStatus) -> Result<Outcome> {
        let output = self.last_output().await;
        let message = format!("the app exited before it answered ({status}){output}");
        if self.judge.capture.status == CaptureStatus::ProcessCrashed {
            return Ok(judge::failed("app_exited", message));
        }
        bail!("{message}")
    }

    /// Sends the recorded request, or waits for the job, and returns the outcome.
    ///
    /// # Errors
    /// The request gets no whole answer, and no failed outcome or divergence explains it.
    pub async fn drive(&mut self) -> Result<Option<Outcome>> {
        if self.judge.capture.is_job() {
            return self.drive_job().await;
        }
        let (capture, timeout) = (&self.judge.capture, self.request_timeout);
        let sent = tokio::select! {
            // An answer that came in just before the exit still counts as the answer.
            biased;
            sent = request::send(capture, self.port, timeout) => sent,
            status = self.app.wait() => return self.exited(status?).await.map(Some),
        };
        if sent.is_err()
            && let Ok(status) = tokio::time::timeout(EXIT_WAIT, self.app.wait()).await
        {
            return self.exited(status?).await.map(Some);
        }
        let ended = self.judge.replayer.wait_end(END_WAIT).await;
        self.judge.answered(sent, ended)
    }

    /// A job sends `end` without waiting, so an app that exits right after it still counts.
    async fn drive_job(&mut self) -> Result<Option<Outcome>> {
        let name = self.judge.capture.job_name().unwrap_or_default().to_owned();
        tokio::select! {
            biased;
            outcome = self.judge.replayer.wait_end(self.request_timeout) => match outcome {
                None if !self.judge.replayer.started() => Err(never_ran(&name, "in time")),
                None => {
                    let message = format!("job {name:?} did not end in time");
                    Ok(Some(judge::failed("no_response", message)))
                }
                ended => Ok(ended),
            },
            status = self.app.wait() => {
                let status = status?;
                match self.judge.replayer.wait_end(END_WAIT).await {
                    Some(outcome) => Ok(Some(outcome)),
                    // An exit before the job says nothing about the job, also for a crash capture.
                    None if !self.judge.replayer.started() => {
                        let output = self.last_output().await;
                        let why = format!("before it exited ({status}){output}");
                        Err(never_ran(&name, &why))
                    }
                    None => self.exited(status).await.map(Some),
                }
            }
        }
    }

    /// The outcome of a hop that another service called, or `None` when none did.
    ///
    /// # Errors
    /// See [`Judge::hop`].
    pub async fn hop_outcome(&mut self) -> Result<Option<Outcome>> {
        let replayer = &self.judge.replayer;
        let mut ended = replayer.wait_end(END_WAIT).await;
        // The caller can answer without it, so a hop that runs gets the time of any request.
        if ended.is_none() && replayer.started() {
            ended = tokio::select! {
                ended = replayer.wait_end(self.request_timeout) => ended,
                _ = self.app.wait() => replayer.wait_end(END_WAIT).await,
            };
        }
        self.judge.hop(ended)
    }

    /// Stops the app and the proxies and gives the verdict. `None` with no divergence means that
    /// no request reached the app, which only a trace hop allows.
    ///
    /// # Errors
    /// See [`Judge::report`].
    pub async fn finish(self, outcome: Result<Option<Outcome>>) -> Result<Report> {
        self.app.kill().await;
        let sockets = (self.running.upstream_sockets(), self.running.guessed_unbound());
        drop(self.running);
        self.judge.report(outcome, sockets)
    }
}

/// How [`launch`] starts an app.
pub(crate) struct Launch<'a> {
    pub hub: Arc<dyn Hub>,
    pub control: Arc<dyn Control>,
    /// Hears of the traffic to the stand-ins for job queues.
    pub queue: Arc<dyn Hub>,
    pub routes: Arc<[Route]>,
    /// The protocols that the app needs, and whether the capture calls Redis.
    pub used: (&'a [Protocol], bool),
    pub port: u16,
    pub output: Output,
    /// The app serves many captures.
    pub warm: bool,
}

/// Starts the proxies with no upstream, and the app with the environment of `capture`. Also gives
/// the variables that point at a queue stand-in.
pub(crate) async fn launch(
    project: &Project,
    capture: &Capture,
    plan: Launch<'_>,
) -> Result<(Running, App, Vec<String>)> {
    let (ca, bundle) = project.interception()?.map_or((None, None), |(ca, b)| (Some(ca), b));
    let any = || Some((ANY_PORT, Mode::Replay));
    let spec = Spec {
        env: &project.config.env,
        control: ANY_PORT,
        http: ANY_PORT,
        http_mode: HttpMode::Replay,
        upstream_tls: None,
        ca,
        routes: plan.routes,
        postgres: any(),
        redis: any(),
        mysql: any(),
        mssql: any(),
        mongodb: any(),
        nats: any(),
        amqp: any(),
        kafka: any(),
        queues: Some(plan.queue),
    };
    let running = servers::start(spec, plan.hub, plan.control).await?;
    let place = (&running.addrs, running.stand_ins, plan.port);
    let (mut env, queue_vars) =
        replay_environment(project, capture, plan.used, place, bundle.as_deref())?;
    if plan.warm {
        env.set.push((WARM_ENV.to_owned(), "1".to_owned()));
    }
    let cfg = &project.config.app;
    let argv = replay_argv(&cfg.command, &cfg.port_env, plan.port);
    let app = App::spawn(&argv, &project.root, &env, &plan.output)?;
    Ok((running, app, queue_vars))
}

/// The variables of the replayed app, and the queue variables among them.
pub(crate) fn replay_environment(
    project: &Project,
    capture: &Capture,
    (used, redis_called): (&[Protocol], bool),
    (addrs, stand_ins, port): (&Addrs, Option<StandIns>, u16),
    bundle: Option<&Path>,
) -> Result<(AppEnv, Vec<String>)> {
    let cfg = &project.config;
    let mongo_db = mongo_db(capture);
    let mode = EnvMode::Replay {
        port_env: &cfg.app.port_env,
        port,
        used,
        recorded: capture.backend_env.as_ref(),
        mongo_db: mongo_db.as_deref(),
        exported: project.portable,
    };
    let inherited = |name: &str| std::env::var(name).ok();
    let mut env = app_env(&mode, addrs, &cfg.env, &inherited, bundle)?;
    let files = dotenv::read(&project.root);
    let recorded = capture.backend_env.as_ref();
    let has_ca = bundle.is_some();
    let shell = &inherited;
    let replayed = pairs::Replayed { shell, files: &files, used, redis_called, recorded, has_ca };
    let paired = pairs::replay(&mut env, addrs, &cfg.env, replayed);
    let queue_env = stand_ins.map(|to| {
        let names = (&cfg.env, env.set.as_slice());
        queues::replay_env(queues::shell(), queues::merge(&files), recorded, names, to)
    });
    let queue_env = queue_env.unwrap_or_default();
    env.unset.retain(|name| !queue_env.known.contains(name));
    let queued: Vec<String> = queue_env.set.iter().map(|(name, _)| name.clone()).collect();
    env.set.extend(queue_env.set);
    let proxies = (addrs, &cfg.env);
    cover_files(&mut env, &mode, proxies, &files, &inherited, bundle.is_some())?;
    let covered = cover_recorded(&mut env, &mode, proxies, &files, &inherited)?;
    let named = |k: &String| {
        cfg.env.contains(k) || [&queued, &paired, &covered].iter().any(|names| names.contains(k))
    };
    let controlled = env.set.iter().filter(|(k, _)| named(k));
    let mut controlled: BTreeMap<String, String> = controlled.cloned().collect();
    // The guard compares names exactly, so it also gets each name as the file spells it.
    for (name, _) in &files {
        let same = controlled.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
        if let Some(value) = same.map(|(_, value)| value.clone()) {
            controlled.insert(name.clone(), value);
        }
    }
    env.set.extend(envfile::guard(project, &files, &controlled)?);
    let stand_in = stand_ins.map(|to| to.redis);
    env.set.push(redis_proxy_env([addrs.redis, stand_in]));
    env.set.push(postgres_proxy_env(addrs.postgres));
    env.set.extend(trace_env(&cfg.trace, capture.is_job().then_some(capture)));
    env.set.extend(timezone::replay_env(capture.timezone.as_deref()));
    env.set.extend(capture.python_hash_seed.map(hash_seed::env));
    Ok((env, queue_env.known))
}

/// The app never started the recorded job, so replay has no verdict on it.
fn never_ran(name: &str, why: &str) -> anyhow::Error {
    anyhow!(
        "the app did not run job {name:?} {why}. No queue delivers it in replay: register the \
         job, then call the SDK's replay-jobs function before the consumer starts \
         (see docs/sdks.md#background-jobs)"
    )
}
