//! `reproit check`: replays the kept checks and kept traces, or the Cloud success baseline,
//! a bounded number at once, and gives the results in the order of the checks.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow, ensure};
use futures_util::{StreamExt, stream};
use reproit_engine::{CheckReport, EngineError};
use reproit_record::{Answer, CallKey, Capture, CaptureId, TraceId, label};
use serde_json::{Value, json};

use crate::answers::{self, AnswerArgs};
use crate::commands::{Done, kept_traces, tagged, with_values};
use crate::config::SinkKind;
use crate::project::Project;
use crate::replay::Report;
use crate::select::{self, Route, Shard};
use crate::system::ServiceSpec;
use crate::tally::{self, Checked, Replayed, Tally};
use crate::values::{self, Overrides};
use crate::{markdown, replay, report, system, trace, warm};

/// The most checks that `reproit check --jobs` replays at once.
pub const MAX_JOBS: usize = 16;

const NO_CHECKS: &str = r#"no checks found. Run "reproit keep <id>" and commit .reproit/checks."#;

/// What `reproit check` does besides replay.
/// The app process that replays a capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Process {
    /// One for each capture.
    #[default]
    New,
    /// One for many captures in each job. See `warm.rs`.
    Shared,
}

impl Process {
    #[must_use]
    pub fn shared(warm: bool) -> Self {
        if warm { Self::Shared } else { Self::New }
    }
}

#[derive(Clone, Debug)]
pub struct CheckOpts {
    /// Send the results to Repro It Cloud.
    pub report: bool,
    /// Diff the response and writes of bug checks too.
    pub diff: bool,
    /// Print a GitHub summary instead of lines.
    pub markdown: bool,
    /// Replay at most this many captures of the Cloud success baseline instead of the kept
    /// checks.
    pub from_cloud: Option<usize>,
    /// How many checks replay at once, 1 to `MAX_JOBS`.
    pub jobs: NonZeroUsize,
    pub process: Process,
    /// Run only this part of the checks.
    pub shard: Option<Shard>,
    /// Run only the captures of these routes, and every kept trace.
    pub routes: Vec<Route>,
}

impl Default for CheckOpts {
    fn default() -> Self {
        let (report, diff, markdown, from_cloud) = (false, false, false, None);
        let (jobs, process) = (NonZeroUsize::MIN, Process::New);
        let (shard, routes) = (None, Vec::new());
        Self { report, diff, markdown, from_cloud, jobs, process, shard, routes }
    }
}

/// One check of a run: a capture (kept, or from the Cloud baseline) or a kept trace.
enum Job {
    Capture(CaptureId),
    Trace(TraceId, PathBuf),
}

/// What every check of one run shares.
pub(crate) struct Run {
    pub(crate) project: Arc<Project>,
    values: Overrides,
    pub(crate) answers: BTreeMap<CallKey, Answer>,
    /// The services of the system, loaded only when kept traces run.
    system: Vec<ServiceSpec>,
    from_cloud: bool,
    pub(crate) diff: bool,
}

impl Run {
    /// Loads the capture `id` and gives it to `read`. Both run on a thread for blocking work.
    pub(crate) async fn load<T: Send + 'static>(
        self: &Arc<Self>,
        id: CaptureId,
        read: impl FnOnce(&Self, Capture) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let fetched =
            if self.from_cloud { Some(self.project.load_capture(&id).await?) } else { None };
        let run = Arc::clone(self);
        let work = move || {
            let mut capture = fetched.map_or_else(|| run.project.load_check(&id), Ok)?;
            values::apply(&mut capture, &run.values)?;
            read(&run, capture)
        };
        tokio::task::spawn_blocking(work).await?
    }

    /// The result of `loaded` from a new app process.
    pub(crate) async fn cold(
        &self,
        id: &CaptureId,
        loaded: Result<Capture>,
    ) -> (Checked, CheckReport) {
        let report = match loaded {
            Ok(capture) => {
                replay::replay(&self.project, capture, self.answers.clone(), self.diff).await
            }
            Err(err) => Err(err),
        };
        self.checked(id, report)
    }

    pub(crate) fn checked(&self, id: &CaptureId, report: Result<Report>) -> (Checked, CheckReport) {
        let replayed = report.map(|mut report| {
            if !self.from_cloud {
                report.answer_into_kept_check();
            }
            Box::new(report)
        });
        let label =
            replayed.as_ref().map_or(id.to_string(), |r| tagged(r.kind, r.name.as_deref(), id));
        let replayed = Replayed::Capture(replayed.map_err(|err| format!("{err:#}")));
        finish(label, replayed, id.to_string(), "capture")
    }

    async fn trace(&self, trace: &TraceId, dir: &Path) -> (Checked, CheckReport) {
        let name = trace::kept_name(dir);
        let shown = name.as_ref().ok().and_then(Option::as_deref);
        let shown = format!("trace {}", label(shown, trace));
        let members = name.and_then(|_| trace::load_kept(dir, &self.system));
        let replayed = match members.and_then(|members| with_values(members, &self.values)) {
            Ok(members) => trace::replay(trace, &members, &self.answers).await,
            Err(err) => Err(err),
        };
        let replayed = Replayed::Trace(replayed.map_err(|err| format!("{err:#}")));
        finish(shown, replayed, trace.to_string(), "trace")
    }

    async fn check(self: &Arc<Self>, job: &Job) -> (Checked, CheckReport) {
        match job {
            Job::Capture(id) => {
                let loaded = self.load(id.clone(), |_, capture| Ok(capture)).await;
                self.cold(id, loaded).await
            }
            Job::Trace(trace, dir) => self.trace(trace, dir).await,
        }
    }

    /// The captures of `routes`, and every trace: it can cross each route of this service.
    async fn on_routes(self: &Arc<Self>, jobs: Vec<Job>, routes: &[Route]) -> Result<Vec<Job>> {
        let readers = std::thread::available_parallelism().map_or(1, usize::from);
        let count = routes.len();
        let routes: Arc<[Route]> = routes.into();
        let kept: Vec<Option<Job>> = stream::iter(jobs)
            .map(|job| async {
                let Job::Capture(id) = &job else { return Some(job) };
                let routes = Arc::clone(&routes);
                let matches = move |_: &Self, capture: Capture| {
                    Ok(routes.iter().any(|route| route.matches(&capture.request)))
                };
                // A check that does not load must still fail the run.
                self.load(id.clone(), matches).await.unwrap_or(true).then_some(job)
            })
            .buffered(readers)
            .collect()
            .await;
        let kept: Vec<Job> = kept.into_iter().flatten().collect();
        select::ensure_matched(kept.len(), count)?;
        Ok(kept)
    }

    /// The results in the order of `jobs`, and how a warm run got them.
    async fn all(
        self: &Arc<Self>,
        jobs: &[Job],
        at_once: usize,
        process: Process,
    ) -> Result<(Vec<(Checked, CheckReport)>, Option<warm::Stats>)> {
        let cold = |jobs| stream::iter(jobs).map(|job| self.check(job)).buffered(at_once).collect();
        if process == Process::New {
            return Ok((cold(jobs).await, None));
        }
        // Traces come after the captures, and each service of one starts anew.
        let captures = jobs.iter().map_while(|job| match job {
            Job::Capture(id) => Some(id.clone()),
            Job::Trace(..) => None,
        });
        let captures: Vec<CaptureId> = captures.collect();
        let (mut results, stats) = warm::run(self, &captures, at_once).await?;
        let traces: Vec<_> = cold(&jobs[captures.len()..]).await;
        results.extend(traces);
        Ok((results, Some(stats)))
    }
}

fn finish(
    label: String,
    replayed: Replayed,
    id: String,
    kind: &'static str,
) -> (Checked, CheckReport) {
    let check = Checked { label, replayed };
    let pass = check.passed();
    (check, CheckReport { id, kind, pass })
}

/// Replays every kept check, and every kept trace with the services of the system, or with
/// `opts.from_cloud` the Cloud success baseline of this service. `opts.jobs` checks run at
/// once, and the output keeps the order of the checks. With the cloud sink or `opts.report`, it
/// sends the results to Repro It Cloud, unless `values` is set. A failed report is printed. A
/// report that Cloud refuses (401, 402, 403) also turns exit code 0 into 2.
///
/// # Errors
/// An answer does not load, the checks folder cannot be read, kept traces exist and the system
/// does not load, or the baseline cannot be fetched or is empty.
pub async fn check(
    project: &Arc<Project>,
    services: &[String],
    values: &Overrides,
    answers: &AnswerArgs,
    opts: CheckOpts,
) -> Result<Done> {
    let answers = answers::load_answers(answers)?;
    let mut jobs: Vec<Job> = match opts.from_cloud {
        Some(limit) => baseline(project, limit).await?,
        None => project.check_ids()?,
    }
    .into_iter()
    .map(Job::Capture)
    .collect();
    if opts.from_cloud.is_none() {
        jobs.extend(kept_traces(project)?.into_iter().map(|(trace, dir)| Job::Trace(trace, dir)));
    }
    let first_trace = jobs.iter().find_map(|job| match job {
        Job::Trace(trace, _) => Some(trace),
        Job::Capture(_) => None,
    });
    let system = match first_trace {
        Some(trace) => system::load(&std::env::current_dir()?, services, trace.as_str())?,
        None => Vec::new(),
    };
    let (from_cloud, diff) = (opts.from_cloud.is_some(), opts.diff);
    let (project_, values_) = (Arc::clone(project), values.clone());
    let run =
        Arc::new(Run { project: project_, values: values_, answers, system, from_cloud, diff });
    if !opts.routes.is_empty() && !jobs.is_empty() {
        jobs = run.on_routes(jobs, &opts.routes).await?;
    }
    let in_all = jobs.len();
    if let Some(shard) = opts.shard {
        jobs = shard.of(jobs);
    }
    let at_once = opts.jobs.get().min(MAX_JOBS);
    let (results, stats) = run.all(&jobs, at_once, opts.process).await?;
    let (checked, reports): (Vec<Checked>, Vec<CheckReport>) = results.into_iter().unzip();
    let (result, mut code) = Tally::of(&checked).result();
    let mut lines = tally::lines(&checked);
    lines.extend(stats.iter().map(warm::Stats::line));
    if checked.is_empty() && in_all > 0 {
        lines.push(format!("no checks in this shard ({in_all} in all shards)"));
    } else if checked.is_empty() {
        lines.push(NO_CHECKS.to_owned());
    } else if code == 0 {
        let unchanged = match tally::unchanged(&checked) {
            0 => String::new(),
            n => format!(": {n} of them only checked for changes, not for correct behavior"),
        };
        lines.push(format!("PASS ({} checks){unchanged}", checked.len()));
    }
    let results: Vec<Value> = checked.iter().map(Checked::json).collect();
    let markdown = opts.markdown && !checked.is_empty();
    let mut text = if markdown { markdown::summary(&checked) } else { lines.join("\n") };
    let mut json = json!({"result": result, "checks": results});
    if let Some(stats) = &stats {
        json["warm"] = stats.json();
    }
    if let Some(shard) = opts.shard {
        json["shard"] = json!({"shard": shard.to_string(), "checks_in_all": in_all});
    }
    let report = opts.report || project.config.sink.kind == SinkKind::Cloud;
    // A `--value` run tests a change that is not in production, so its regressions must not
    // reach Cloud and the issue trackers.
    if report && !values.is_empty() {
        text = format!("{text}\nnot reported to Repro It Cloud: --value replays are what-if runs");
    } else if report {
        let sent = report::send(project, &reports, from_cloud).await;
        json["reported"] = json!(sent.is_ok());
        let line = sent.unwrap_or_else(|err| match err.downcast_ref() {
            // Cloud does not take this key, so CI must not stay green without reports.
            Some(EngineError::Refused { status, text }) => {
                let passed =
                    if code == 0 && !checked.is_empty() { "checks passed, but " } else { "" };
                code = if code == 0 { 2 } else { code };
                json["report_error"] = json!(text);
                let what = if checked.is_empty() { "API key" } else { "report" };
                format!("{passed}the {what} was refused ({status}): {text}")
            }
            _ => format!("WARNING: {err:#}"),
        });
        text = format!("{text}\n{line}");
    }
    Ok(Done { json, text, code })
}

/// The capture IDs of the Cloud success baseline of this project's service.
async fn baseline(project: &Project, limit: usize) -> Result<Vec<CaptureId>> {
    let key = &project.config.sink.api_key_env;
    ensure!(
        project.config.sink.kind == SinkKind::Cloud,
        "--from-cloud needs Repro It Cloud: run `reproit init --cloud` and set ${key}"
    );
    let service = project.config.service_name(&project.root);
    let ids = project.cloud()?.baseline(service.as_deref(), limit).await;
    let ids = ids.map_err(|err| anyhow!("cannot fetch the baseline from Repro It Cloud: {err}"))?;
    let shown = service.as_deref().unwrap_or("(none)");
    ensure!(
        !ids.is_empty(),
        "Repro It Cloud has no success captures for service {shown}: record with \
         [record] sample_success_cooldown_secs set, or set [trace] service"
    );
    Ok(ids)
}
