//! `list`, `<id>`, `keep`, `check`, and `remove`. Each returns its JSON, its text, and its exit
//! code, so that the command line and the MCP server give the same answers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use reproit_engine::{CheckReport, EngineError};
use reproit_record::{CaptureId, Kind, TraceId, clean_name, label};
use serde_json::{Value, json};

use crate::config::SinkKind;
use crate::output::{self, BugRow};
use crate::project::Project;
use crate::replay::{self, Report, Verdict};
use crate::{report, system, trace};

pub struct Done {
    pub json: Value,
    pub text: String,
    pub code: i32,
}

/// Which captures `reproit list` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Sink,
    Kept,
    All,
}

impl Scope {
    #[must_use]
    pub fn from_flags(kept: bool, all: bool) -> Self {
        match (kept, all) {
            (_, true) => Self::All,
            (true, false) => Self::Kept,
            (false, false) => Self::Sink,
        }
    }
}

/// Lists captures, newest first (only success checks with `success`), and the warning for
/// requests dropped as ambiguous.
///
/// # Errors
/// The sink or the checks folder cannot be listed.
pub async fn list(project: &Project, scope: Scope, success: bool) -> Result<Done> {
    let err = |err| anyhow!("cannot list captures: {err}");
    let mut in_sink = BTreeSet::from_iter(project.store.list().await.map_err(err)?);
    let kept = BTreeSet::from_iter(project.check_ids()?);
    in_sink.retain(|_| scope != Scope::Kept);
    let ids = if scope == Scope::Sink { in_sink.clone() } else { &in_sink | &kept };
    let stats = project.store.load_stats().await.map_err(err)?;
    let warnings: Vec<String> = output::warning(&stats).into_iter().collect();
    let (mut rows, mut lines, mut unreadable) = (Vec::new(), warnings.clone(), Vec::new());
    let mut trace_lines = Vec::new();
    let mut trace_names = BTreeMap::new();
    let mut traces = Vec::new();
    for (trace, dir) in kept_traces(project)? {
        let name = trace::kept_name(&dir)?;
        // Kept traces are checks too, so `--kept` and `--all` list them, as docs/protocol.md says.
        if scope != Scope::Sink && !success {
            trace_lines.push(format!("[trace] {}  kept", label(name.as_deref(), &trace)));
            let services = trace::kept_services(&dir)?;
            traces
                .push(json!({"trace_id": trace, "name": name, "kept": true, "services": services}));
        }
        trace_names.insert(trace.to_string(), name);
    }
    // The ID starts with the record time, so reverse ID order is newest first.
    for id in ids.iter().rev() {
        let loaded = if in_sink.contains(id) {
            project.load_capture(id).await
        } else {
            project.load_check(id)
        };
        match loaded {
            Ok(capture) if success && capture.kind != Kind::Success => {}
            Ok(capture) => {
                let mut row = BugRow { kept: kept.contains(id), ..BugRow::from(&capture) };
                row.trace_name = row.trace_id.as_ref().and_then(|t| trace_names.get(t)?.clone());
                lines.push(output::bug_line(&row));
                rows.push(row);
            }
            Err(err) => {
                lines.push(format!("{id}  unreadable: {err:#}"));
                unreadable.push(json!({"id": id, "error": format!("{err:#}")}));
            }
        }
    }
    lines.extend(trace_lines);
    if rows.is_empty() && unreadable.is_empty() && traces.is_empty() {
        lines.push("no captures".to_owned());
    }
    let json = json!({"bugs": rows, "traces": traces, "unreadable": unreadable,
        "warnings": warnings,
        "dropped_ambiguous": stats.dropped_ambiguous,
        "ambiguous_by_protocol": stats.ambiguous_by_protocol});
    Ok(Done { json, text: lines.join("\n"), code: 0 })
}

/// `reproit <id>`: replays one capture from the sink.
///
/// # Errors
/// The capture, an answer, or the app cannot be loaded or started.
pub async fn replay_id(
    project: &Project,
    id: &CaptureId,
    answers: &[(String, PathBuf)],
) -> Result<Done> {
    let answers = replay::load_answers(answers)?;
    let capture = project.load_capture(id).await?;
    let report = replay::replay(project, capture, answers).await?;
    Ok(done(&report))
}

fn done(report: &Report) -> Done {
    Done {
        json: serde_json::to_value(report).unwrap_or(Value::Null),
        text: output::report_text(report),
        code: report.result.exit_code(),
    }
}

/// How `reproit keep` treats a capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepMode {
    /// Keep the sink capture as a new check, or replace the kept one.
    New,
    /// Give the kept check new answers. Its stored answers stay unless a new one has its key.
    Update,
}

/// Replays the capture with `answers` and keeps it as a check only when the replay is `fixed`
/// (or `pass`). The kept check stores the answers, so `reproit check` needs no flags. A `name`
/// (empty clears it) is set on the kept check and, with the cloud sink, in Cloud.
///
/// # Errors
/// As for [`replay_id`], the name is not valid, an update has no kept check, or the check
/// cannot be written.
pub async fn keep(
    project: &Project,
    id: &CaptureId,
    name: Option<&str>,
    answers: &[(String, PathBuf)],
    mode: KeepMode,
) -> Result<Done> {
    let name = name.map(clean_name).transpose()?;
    let answers = replay::read_answers(answers)?;
    let mut capture = match mode {
        KeepMode::New => project.load_capture(id).await?,
        KeepMode::Update if project.check_path(id).is_file() => project.load_check(id)?,
        KeepMode::Update => bail!("{id} is not a kept check, so there is nothing to update"),
    };
    if let Some(name) = &name {
        capture.name.clone_from(name);
    }
    capture.answers.extend(answers);
    let report = replay::replay(project, capture.clone(), BTreeMap::new()).await?;
    let mut done = done(&report);
    if !matches!(report.result, Verdict::Fixed | Verdict::Pass) {
        let what = match mode {
            KeepMode::New => "not kept",
            KeepMode::Update => "not updated (the kept check stays as it was)",
        };
        let why = "only a fixed bug or a passing success check becomes a check";
        done.text = format!("{}\n{what}: {why}", done.text);
        return Ok(done);
    }
    let path = project.write_check(&capture)?;
    let shown = path.strip_prefix(&project.root).unwrap_or(&path).display();
    let verb = if mode == KeepMode::Update { "updated" } else { "kept" };
    done.text = format!("{}\n{verb} {shown} (commit it)", done.text);
    done.json["kept"] = json!(shown.to_string());
    if let Some(name) = name.filter(|_| project.config.sink.kind == SinkKind::Cloud)
        && let Err(err) = cloud_rename(project, id, name.as_deref()).await
    {
        done.text = format!("{}\nWARNING: {err:#}", done.text);
    }
    Ok(done)
}

/// Replays every kept check, and every kept trace with the services of the system. With the
/// cloud sink or `report`, it sends the results to Repro It Cloud. A failed report is printed
/// and does not change the result.
///
/// # Errors
/// The checks folder cannot be read, or kept traces exist and the system does not load.
pub async fn check(project: &Project, services: &[String], report: bool) -> Result<Done> {
    let ids = project.check_ids()?;
    let traces = kept_traces(project)?;
    let (mut results, mut lines) = (Vec::new(), Vec::new());
    let mut tally = Tally::default();
    let mut reports = Vec::new();
    for id in &ids {
        let replayed = match project.load_check(id) {
            Ok(capture) => replay::replay(project, capture, BTreeMap::new()).await,
            Err(err) => Err(err),
        };
        let shown =
            replayed.as_ref().map_or(id.to_string(), |r| tagged(r.kind, r.name.as_deref(), id));
        let replayed = replayed.map(|report| {
            let summary = output::outcome_summary(report.status, report.error.as_ref());
            let json = serde_json::to_value(&report).unwrap_or(Value::Null);
            (report.result, json, summary, output::report_text(&report))
        });
        let pass = tally.add(&shown, replayed, &mut lines, &mut results);
        reports.push(CheckReport { id: id.to_string(), kind: "capture", pass });
    }
    if !traces.is_empty() {
        let system = system::load(&std::env::current_dir()?, services)?;
        for (trace, dir) in &traces {
            let name = trace::kept_name(dir);
            let shown =
                format!("trace {}", label(name.as_ref().ok().and_then(Option::as_deref), trace));
            let replayed = match name.and_then(|_| trace::load_kept(dir, &system)) {
                Ok(members) => trace::replay(trace, &members, &BTreeMap::new()).await,
                Err(err) => Err(err),
            };
            // The summary is the trace text after `trace <id>: `: the verdict, then each service.
            let replayed = replayed.map(|run| {
                let summary = run.text.split_once(": ").map_or(&*run.text, |(_, rest)| rest);
                (run.verdict, run.json, summary.to_owned(), run.text)
            });
            let pass = tally.add(&shown, replayed, &mut lines, &mut results);
            reports.push(CheckReport { id: trace.to_string(), kind: "trace", pass });
        }
    }
    let (result, code) = tally.result();
    if code == 0 {
        lines.push(format!("PASS ({} checks)", ids.len() + traces.len()));
    }
    let mut json = json!({"result": result, "checks": results});
    if report || project.config.sink.kind == SinkKind::Cloud {
        let sent = report::send(project, &reports).await;
        json["reported"] = json!(sent.is_ok());
        lines.push(sent.unwrap_or_else(|err| format!("WARNING: {err:#}")));
    }
    Ok(Done { json, text: lines.join("\n"), code })
}

#[derive(Default)]
struct Tally {
    fails: u32,
    diverged: u32,
    errors: u32,
}

impl Tally {
    /// Notes one replayed check (verdict, JSON, outcome summary, full text). True if it passed.
    fn add(
        &mut self,
        name: &str,
        replayed: Result<(Verdict, Value, String, String)>,
        lines: &mut Vec<String>,
        results: &mut Vec<Value>,
    ) -> bool {
        let (verdict, json, summary, text) = match replayed {
            Ok(replayed) => replayed,
            Err(err) => {
                self.errors += 1;
                lines.push(format!("ERROR {name}: {err:#}"));
                results.push(json!({"id": name, "result": "error", "message": format!("{err:#}")}));
                return false;
            }
        };
        results.push(json);
        match verdict {
            Verdict::Fixed | Verdict::NotCalled | Verdict::Pass => {
                lines.push(format!("PASS {name}"));
                return true;
            }
            Verdict::StillFails | Verdict::Regression => {
                self.fails += 1;
                let detail =
                    if summary.is_empty() { String::new() } else { format!(": {summary}") };
                lines.push(format!("REGRESSION {name}{detail}"));
            }
            Verdict::Diverged => {
                self.diverged += 1;
                lines.push(text);
            }
        }
        false
    }

    fn result(&self) -> (&'static str, i32) {
        match (self.fails, self.diverged, self.errors) {
            (0, 0, 0) => ("pass", 0),
            (1.., _, _) => ("regression", 1),
            (0, 1.., _) => ("diverged", 3),
            (0, 0, 1..) => ("error", 2),
        }
    }
}

/// The kept traces: `trace-<trace_id>` folders in the checks folder, sorted.
fn kept_traces(project: &Project) -> Result<Vec<(TraceId, PathBuf)>> {
    let entries = match std::fs::read_dir(project.checks_dir()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut traces = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(id) = name.strip_prefix("trace-").filter(|_| path.is_dir()) {
            let id =
                TraceId::try_from(id.to_owned()).map_err(|e| anyhow!("{}: {e}", path.display()))?;
            traces.push((id, path));
        }
    }
    traces.sort();
    Ok(traces)
}

/// `reproit trace <trace_id>`: replays every capture of the trace together.
///
/// # Errors
/// The system or a capture does not load, or a service does not start.
pub async fn trace(
    trace: &TraceId,
    services: &[String],
    answers: &[(String, PathBuf)],
) -> Result<Done> {
    let answers = replay::load_answers(answers)?;
    let system = system::load(&std::env::current_dir()?, services)?;
    let members = trace::find(&system, trace).await?;
    let run = trace::replay(trace, &members, &answers).await?;
    Ok(Done { json: run.json, text: run.text, code: run.verdict.exit_code() })
}

/// Replays the trace and keeps it as a check only when it is `fixed`. Each capture stays sealed
/// with the key of its own service, in `.reproit/checks/trace-<trace_id>/<service>.cap`. A
/// `name` (empty clears it) is set on the kept trace.
///
/// # Errors
/// As for [`trace`], the name is not valid, there is no current project, or a file cannot be
/// written.
pub async fn keep_trace(trace: &TraceId, services: &[String], name: Option<&str>) -> Result<Done> {
    let name = name.map(clean_name).transpose()?;
    let project = Project::open()?;
    let system = system::load(&std::env::current_dir()?, services)?;
    let members = trace::find(&system, trace).await?;
    let run = trace::replay(trace, &members, &BTreeMap::new()).await?;
    let mut done = Done { json: run.json, text: run.text, code: run.verdict.exit_code() };
    if run.verdict != Verdict::Fixed {
        done.text.push_str("\nnot kept: only a fixed trace becomes a check");
        return Ok(done);
    }
    let dir = trace::kept_dir(&project, trace);
    for member in &members {
        member.project.write_sealed(&dir.join(format!("{}.cap", member.name)), &member.capture)?;
    }
    name.map(|name| trace::set_kept_name(&dir, name.as_deref())).transpose()?;
    let shown = dir.strip_prefix(&project.root).unwrap_or(&dir).display().to_string();
    done.text = format!("{}\nkept {shown} (commit it with .reproit/system.toml)", done.text);
    done.json["kept"] = json!(shown);
    Ok(done)
}

/// Sets the display name of a capture, or clears it with an empty `name`: on the kept check, and
/// in Cloud with the cloud sink. The capture is found by its ID only.
///
/// # Errors
/// The name is not valid, the capture is neither kept nor in Cloud, or a write fails.
pub async fn rename(project: &Project, id: &CaptureId, name: &str) -> Result<Done> {
    let name = clean_name(name)?;
    let kept = project.check_path(id).is_file();
    if kept {
        let mut capture = project.load_check(id)?;
        capture.name.clone_from(&name);
        project.write_check(&capture)?;
    }
    let cloud = project.config.sink.kind == SinkKind::Cloud;
    if cloud {
        cloud_rename(project, id, name.as_deref()).await?;
    } else if !kept {
        bail!("{id} is not a kept check, and only kept checks and Cloud captures have names");
    }
    let shown = label(name.as_deref(), id);
    let text = if name.is_some() { format!("renamed {shown}") } else { format!("unnamed {id}") };
    Ok(Done { json: json!({"id": id, "name": name, "kept": kept, "cloud": cloud}), text, code: 0 })
}

/// Sets the display name of a kept trace, or clears it with an empty `name`.
///
/// # Errors
/// The name is not valid, the trace is not kept, or the write fails.
pub fn rename_trace(project: &Project, trace: &TraceId, name: &str) -> Result<Done> {
    let name = clean_name(name)?;
    let dir = trace::kept_dir(project, trace);
    if !dir.is_dir() {
        bail!("trace {trace} is not kept, and only kept traces have names");
    }
    trace::set_kept_name(&dir, name.as_deref())?;
    let verb = if name.is_some() { "renamed" } else { "unnamed" };
    let text = format!("{verb} trace {}", label(name.as_deref(), trace));
    Ok(Done { json: json!({"trace_id": trace, "name": name, "kept": true}), text, code: 0 })
}

async fn cloud_rename(project: &Project, id: &CaptureId, name: Option<&str>) -> Result<()> {
    let mut name = name.map(str::to_owned);
    if let Some(name) = &mut name {
        project.redactor().text(name);
    }
    let cloud = project.cloud()?;
    cloud
        .rename(id, name.as_deref())
        .await
        .map_err(|err| anyhow!("cannot rename {id} in Cloud: {err}"))
}

/// Deletes the capture from the sink and from the kept checks. With `kept_only`, it deletes
/// only the kept check and the sink capture stays.
///
/// # Errors
/// The capture is in neither place (with `kept_only`: it is not kept), or a delete fails.
pub async fn remove(project: &Project, id: &CaptureId, kept_only: bool) -> Result<Done> {
    let path = project.check_path(id);
    if kept_only {
        if !delete_check(&path)? {
            bail!("{id} is not a kept check");
        }
        return Ok(Done {
            json: json!({"id": id, "removed_from_sink": false, "removed_check": true}),
            text: format!("removed {}\nthe capture stays in the sink", path.display()),
            code: 0,
        });
    }
    let in_sink = project.store.remove(id).await;
    let in_checks = delete_check(&path)?;
    let mut lines = Vec::new();
    let mut code = 0;
    match (&in_sink, in_checks) {
        (Err(err), false) => bail!("cannot remove {id}: {err}"),
        (Ok(()), _) => lines.push(format!("removed {id} from the sink")),
        (Err(EngineError::NotFound(_)), true) => {}
        // The capture would stay in the sink without a word, so the failure is shown.
        (Err(err), true) => {
            lines.push(format!("cannot remove {id} from the sink: {err}"));
            code = 2;
        }
    }
    if in_checks {
        lines.push(format!("removed {}", path.display()));
    }
    Ok(Done {
        json: json!({"id": id, "removed_from_sink": in_sink.is_ok(), "removed_check": in_checks}),
        text: lines.join("\n"),
        code,
    })
}

/// Deletes a kept check file. False when there is none.
fn delete_check(path: &std::path::Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => bail!("cannot delete {}: {err}", path.display()),
    }
}

/// `[bug] name (id)` or `[success] id`: the label of a capture in lists and check lines.
#[must_use]
pub fn tagged(kind: Kind, name: Option<&str>, id: &CaptureId) -> String {
    format!("{} {}", kind.tag(), label(name, id))
}
