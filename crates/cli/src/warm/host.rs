//! One app process that serves many captures, with its proxies.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use reproit_engine::{
    Hider, QueueHub, Relay, RelayQueue, Replayer, has_unreadable, message_strings,
};
use reproit_record::{Capture, Protocol};

use super::client::Connection;
use crate::app::{App, Output};
use crate::app_ports::{AppPort, lease_ports};
use crate::appenv::{calls_of, used_protocols};
use crate::check::Run;
use crate::judge::Judge;
use crate::proof::Proof;
use crate::replay::{END_WAIT, EXIT_WAIT, Launch, Report, Verdict, launch, secrets};
use crate::servers::Running;

/// A warm replay that takes longer runs again in a new process, with the limit of the config.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
/// A process is broken after this many results in a row that a new process did not confirm.
const MAX_STRIKES: usize = 3;
/// After this many processes that did not pass one capture, the rest of the group runs cold.
const MAX_USELESS: usize = 2;
/// The time for the process to end by itself after its last capture.
const LAST_WAIT: Duration = Duration::from_millis(50);

/// Why the result of a warm replay does not count, so that a new process decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Why {
    /// The capture, or the app, cannot share a process.
    Unsupported,
    /// The app passed, but it did not make each recorded call.
    SkippedCall,
    /// Any result but a pass.
    NotPassed,
    /// The app passed, and then its process ended by itself.
    Exited,
    /// A defect of these captures shows only in a new process.
    Hidden,
}

struct Process {
    app: App,
    running: Running,
    relay: Arc<Relay>,
    connection: Connection,
    queue_vars: Vec<String>,
    /// The capture that the app started with still waits for its request.
    unused: Option<(Arc<Replayer>, Arc<QueueHub>)>,
    passed: bool,
    strikes: usize,
    exited: bool,
    /// Held until the app has ended.
    _port: AppPort,
}

/// The process of one worker, for captures that can share it.
#[derive(Default)]
pub(super) struct Host {
    process: Option<Process>,
    useless: usize,
    pub(super) started: usize,
    exited: bool,
}

fn targets(run: &Run, capture: &Capture) -> (Arc<Replayer>, Arc<QueueHub>) {
    let (capture, answers) = (capture.clone(), run.answers.clone());
    let replayer = if run.project.portable {
        Replayer::portable(capture, answers)
    } else {
        Replayer::new(capture, answers)
    };
    let queue = QueueHub::new(Arc::clone(&replayer));
    (replayer, queue)
}

impl Process {
    async fn start(run: &Run, capture: &Capture) -> Result<Self> {
        let (replayer, queue) = targets(run, capture);
        let relay = Relay::new((Arc::clone(&replayer), Arc::clone(&queue)));
        let port = lease_ports(1)?.remove(0);
        let answers: Vec<_> = run.answers.keys().cloned().collect();
        let used = used_protocols(capture, &answers);
        let plan = Launch {
            hub: relay.clone(),
            control: relay.clone(),
            queue: Arc::new(RelayQueue(Arc::clone(&relay))),
            routes: Arc::new([]),
            used: (&used, calls_of(capture, &answers).contains(&Protocol::Redis)),
            port: port.number(),
            // A capture hides its own secrets only, and this output can hold those of another
            // one. Each result that is not a pass comes from a new process, which prints.
            output: Output::Discard,
            warm: true,
        };
        let (running, mut app, queue_vars) = launch(&run.project, capture, plan).await?;
        let cfg = &run.project.config.app;
        let limit = Duration::from_millis(cfg.ready_timeout_ms);
        if let Err(err) = app.wait_ready(port.number(), &cfg.port_env, limit).await {
            app.kill().await;
            return Err(err);
        }
        let connection = Connection::to(port.number());
        let unused = Some((replayer, queue));
        let (passed, strikes, exited) = (false, 0, false);
        Ok(Self {
            app,
            running,
            relay,
            connection,
            queue_vars,
            unused,
            passed,
            strikes,
            exited,
            _port: port,
        })
    }

    /// Replays `capture`. Only a pass with every recorded call is a result.
    async fn replay(&mut self, run: &Run, capture: &Capture) -> Result<Report, Why> {
        let (replayer, queue) = if let Some(first) = self.unused.take() {
            first
        } else {
            let next = targets(run, capture);
            if self.relay.knows(&capture.op_id) || !self.relay.fits(&next.0) {
                return Err(Why::Unsupported);
            }
            self.relay.activate((Arc::clone(&next.0), Arc::clone(&next.1)));
            next
        };
        let sockets = self.running.upstream_sockets();
        let limit = Duration::from_millis(run.project.config.app.request_timeout_ms);
        let limit = limit.min(ANSWER_LIMIT);
        let (began, reached) = (Instant::now(), || replayer.started());
        let sent = tokio::select! {
            biased;
            sent = self.connection.send(capture, limit, reached) => sent,
            status = self.app.wait() => Err(anyhow!("the app exited: {status:?}")),
        };
        if sent.is_err() {
            self.exited = !matches!(self.app.exit_within(EXIT_WAIT).await, Ok(None));
            if self.exited || began.elapsed() >= limit {
                self.strikes = MAX_STRIKES; // The process is gone or hangs.
            }
            return Err(Why::NotPassed);
        }
        let ended = replayer.wait_end(END_WAIT).await;
        if ended.is_none() {
            // Another program can have answered, or an SDK that does not know this request.
            return Err(Why::NotPassed);
        }
        let judge = Judge {
            capture: capture.clone(),
            diff: run.diff,
            ignore_fields: run.project.config.check.ignore_response_fields.clone(),
            routed: false,
            replayer: Arc::clone(&replayer),
            queue,
            queue_vars: self.queue_vars.clone(),
            hider: hider(run, capture),
            proof: Proof::of(&run.project, capture, run.answers.is_empty()),
        };
        let outcome = judge.answered(sent, ended);
        let opened = self.running.upstream_sockets() - sockets;
        let report = judge.report(outcome, (opened, self.running.guessed_unbound()));
        match report {
            Ok(report) if !matches!(report.result, Verdict::Pass | Verdict::Fixed) => {
                Err(Why::NotPassed)
            }
            Ok(_) if opened > 0 || !replayer.is_complete() => Err(Why::SkippedCall),
            Ok(report) => Ok(report),
            Err(_) => Err(Why::NotPassed),
        }
    }

    async fn stop(self) {
        self.app.kill().await;
    }
}

/// Hides the secrets of `capture` in its report.
fn hider(run: &Run, capture: &Capture) -> Arc<Hider> {
    let known: BTreeSet<String> = secrets(&run.project, capture);
    let hider = Hider::new(&run.project.redactor(), &known);
    Arc::new(hider.printing_none_of(&message_strings(capture)).blind(has_unreadable(capture)))
}

impl Host {
    /// Replays `capture` in the process, which starts when there is none.
    pub(super) async fn replay(&mut self, run: &Run, capture: &Capture) -> Result<Report, Why> {
        if self.process.is_none() {
            if self.useless >= MAX_USELESS {
                return Err(Why::Unsupported);
            }
            self.started += 1;
            // The cold replay of this capture gives the error of an app that does not start.
            let Ok(process) = Process::start(run, capture).await else {
                self.useless += 1;
                return Err(Why::Unsupported);
            };
            self.process = Some(process);
        }
        let Some(process) = &mut self.process else { return Err(Why::Unsupported) };
        let result = process.replay(run, capture).await;
        if result.is_ok() {
            (process.passed, process.strikes, self.useless) = (true, 0, 0);
        }
        self.exited |= process.exited;
        self.stop_broken().await;
        result
    }

    /// A new process passed the capture that this one did not.
    pub(super) async fn strike(&mut self) {
        if let Some(process) = &mut self.process {
            process.strikes += 1;
        }
        self.stop_broken().await;
    }

    async fn stop_broken(&mut self) {
        if let Some(process) = self.process.as_ref().filter(|p| p.strikes >= MAX_STRIKES) {
            self.useless += usize::from(!process.passed);
            self.stop().await;
        }
    }

    /// True once after a process ended by itself. An error that nobody handled can end it after
    /// the answer, so the capture before is the suspect.
    pub(super) fn take_exited(&mut self) -> bool {
        std::mem::take(&mut self.exited)
    }

    /// True when the process that served other requests passes `capture`.
    pub(super) async fn passes_again(&mut self, run: &Run, capture: &Capture) -> bool {
        self.process.is_some() && self.replay(run, capture).await.is_ok()
    }

    pub(super) async fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            self.exited |= !matches!(process.app.exit_within(LAST_WAIT).await, Ok(None));
            process.stop().await;
        }
    }
}
