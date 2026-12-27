//! `reproit check`: replays the kept checks and kept traces, or the Cloud success baseline,
//! a bounded number at once, and gives the results in the order of the checks.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::{Result, anyhow, ensure};
use futures_util::{StreamExt, stream};
use reproit_engine::{CheckReport, EngineError};
use reproit_record::{Answer, CallKey, CaptureId, TraceId, label};
use serde_json::{Value, json};

use crate::answers::{self, AnswerArgs};
use crate::commands::{Done, kept_traces, tagged, with_values};
use crate::config::SinkKind;
use crate::project::Project;
use crate::system::ServiceSpec;
use crate::tally::{self, Checked, Replayed, Tally};
use crate::values::{self, Overrides};
use crate::{markdown, replay, report, system, trace};

/// The most checks that `reproit check --jobs` replays at once.
pub const MAX_JOBS: usize = 16;

const NO_CHECKS: &str = r#"no checks found. Run "reproit keep <id>" and commit .reproit/checks."#;

/// What `reproit check` does besides replay.
#[derive(Clone, Copy, Debug)]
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
}

impl Default for CheckOpts {
    fn default() -> Self {
        let (report, diff, markdown, from_cloud) = (false, false, false, None);
        Self { report, diff, markdown, from_cloud, jobs: NonZeroUsize::MIN }
    }
}

/// One check of a run: a capture (kept, or from the Cloud baseline) or a kept trace.
enum Job {
    Capture(CaptureId),
    Trace(TraceId, PathBuf),
}

/// What every check of one run shares.
struct Run<'a> {
    project: &'a Project,
    values: &'a Overrides,
    answers: BTreeMap<CallKey, Answer>,
    /// The services of the system, loaded only when kept traces run.
    system: Vec<ServiceSpec>,
    from_cloud: bool,
    diff: bool,
}

impl Run<'_> {
    async fn check(&self, job: &Job) -> (Checked, CheckReport) {
        let (label, replayed, id, kind) = match job {
            Job::Capture(id) => {
                let loaded = if self.from_cloud {
                    self.project.load_capture(id).await
                } else {
                    self.project.load_check(id)
                };
                let replayed = match loaded.and_then(|mut capture| {
                    values::apply(&mut capture.ticks, self.values)?;
                    Ok(capture)
                }) {
                    Ok(capture) => {
                        let answers = self.answers.clone();
                        let report =
                            replay::replay(self.project, capture, answers, self.diff).await;
                        report.map(|mut report| {
                            if !self.from_cloud {
                                report.answer_into_kept_check();
                            }
                            report
                        })
                    }
                    Err(err) => Err(err),
                };
                let label = replayed
                    .as_ref()
                    .map_or(id.to_string(), |r| tagged(r.kind, r.name.as_deref(), id));
                let replayed = replayed.map(Box::new).map_err(|err| format!("{err:#}"));
                (label, Replayed::Capture(replayed), id.to_string(), "capture")
            }
            Job::Trace(trace, dir) => {
                let name = trace::kept_name(dir);
                let shown = name.as_ref().ok().and_then(Option::as_deref);
                let label = format!("trace {}", label(shown, trace));
                let members = name.and_then(|_| trace::load_kept(dir, &self.system));
                let replayed = match members.and_then(|members| with_values(members, self.values)) {
                    Ok(members) => trace::replay(trace, &members, &self.answers).await,
                    Err(err) => Err(err),
                };
                let replayed = Replayed::Trace(replayed.map_err(|err| format!("{err:#}")));
                (label, replayed, trace.to_string(), "trace")
            }
        };
        let check = Checked { label, replayed };
        let pass = check.passed();
        (check, CheckReport { id, kind, pass })
    }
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
    project: &Project,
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
    let run = Run { project, values, answers, system, from_cloud, diff };
    let jobs_at_once = opts.jobs.get().min(MAX_JOBS);
    let runs = stream::iter(&jobs).map(|job| run.check(job)).buffered(jobs_at_once);
    let (checked, reports): (Vec<Checked>, Vec<CheckReport>) =
        runs.collect::<Vec<_>>().await.into_iter().unzip();
    let (result, mut code) = Tally::of(&checked).result();
    let mut lines = tally::lines(&checked);
    if checked.is_empty() {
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
