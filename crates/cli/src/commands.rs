//! `list`, `<id>`, `keep`, `check`, and `remove`. Each returns its JSON, its text, and its exit
//! code, so that the command line and the MCP server give the same answers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use reproit_record::CaptureId;
use serde_json::{Value, json};

use crate::output::{self, BugRow};
use crate::project::Project;
use crate::replay::{self, Report, Verdict};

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

/// Lists captures, newest first, and the warning for requests dropped as ambiguous.
///
/// # Errors
/// The sink or the checks folder cannot be listed.
pub async fn list(project: &Project, scope: Scope) -> Result<Done> {
    let err = |err| anyhow!("cannot list captures: {err}");
    let mut in_sink = BTreeSet::from_iter(project.store.list().await.map_err(err)?);
    let kept = BTreeSet::from_iter(project.check_ids()?);
    in_sink.retain(|_| scope != Scope::Kept);
    let ids = if scope == Scope::Sink { in_sink.clone() } else { &in_sink | &kept };
    let stats = project.store.load_stats().await.map_err(err)?;
    let warnings: Vec<String> = output::warning(&stats).into_iter().collect();
    let (mut rows, mut lines, mut unreadable) = (Vec::new(), warnings.clone(), Vec::new());
    // The ID starts with the record time, so reverse ID order is newest first.
    for id in ids.iter().rev() {
        let loaded = if in_sink.contains(id) {
            project.load_capture(id).await
        } else {
            project.load_check(id)
        };
        match loaded {
            Ok(capture) => {
                let row = BugRow { kept: kept.contains(id), ..BugRow::from(&capture) };
                lines.push(output::bug_line(&row));
                rows.push(row);
            }
            Err(err) => {
                lines.push(format!("{id}  unreadable: {err:#}"));
                unreadable.push(json!({"id": id, "error": format!("{err:#}")}));
            }
        }
    }
    if ids.is_empty() {
        lines.push("no captures".to_owned());
    }
    let json = json!({"bugs": rows, "unreadable": unreadable, "warnings": warnings,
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

/// Replays the capture and keeps it as a check only when the replay is `fixed`.
///
/// # Errors
/// As for [`replay_id`], or the check cannot be written.
pub async fn keep(project: &Project, id: &CaptureId) -> Result<Done> {
    let capture = project.load_capture(id).await?;
    let report = replay::replay(project, capture.clone(), BTreeMap::new()).await?;
    let mut done = done(&report);
    if report.result == Verdict::Fixed {
        let path = project.write_check(&capture)?;
        let shown = path.strip_prefix(&project.root).unwrap_or(&path).display();
        done.text = format!("{}\nkept {shown} (commit it)", done.text);
        done.json["kept"] = json!(shown.to_string());
    } else {
        done.text = format!("{}\nnot kept: only a fixed capture becomes a check", done.text);
    }
    Ok(done)
}

/// Replays every kept check.
///
/// # Errors
/// The checks folder cannot be read.
pub async fn check(project: &Project) -> Result<Done> {
    let ids = project.check_ids()?;
    let (mut results, mut lines) = (Vec::new(), Vec::new());
    let (mut fails, mut diverged, mut errors) = (0_u32, 0_u32, 0_u32);
    for id in &ids {
        let replayed = match project.load_check(id) {
            Ok(capture) => replay::replay(project, capture, BTreeMap::new()).await,
            Err(err) => Err(err),
        };
        match replayed {
            Ok(report) => {
                let summary = output::outcome_summary(report.status, report.error.as_ref());
                match report.result {
                    Verdict::Fixed => {}
                    Verdict::StillFails => {
                        fails += 1;
                        lines.push(format!("REGRESSION {id}: {summary}"));
                    }
                    Verdict::Diverged => {
                        diverged += 1;
                        lines.push(output::report_text(&report));
                    }
                }
                results.push(serde_json::to_value(&report).unwrap_or(Value::Null));
            }
            Err(err) => {
                errors += 1;
                lines.push(format!("ERROR {id}: {err:#}"));
                results.push(json!({"id": id, "result": "error", "message": format!("{err:#}")}));
            }
        }
    }
    let (result, code) = match (fails, diverged, errors) {
        (0, 0, 0) => ("pass", 0),
        (1.., _, _) => ("regression", 1),
        (0, 1.., _) => ("diverged", 3),
        (0, 0, 1..) => ("error", 2),
    };
    if code == 0 {
        lines.push(format!("PASS ({} checks)", ids.len()));
    }
    Ok(Done { json: json!({"result": result, "checks": results}), text: lines.join("\n"), code })
}

/// Deletes the capture from the sink and from the kept checks.
///
/// # Errors
/// The capture is in neither place, or a delete fails.
pub async fn remove(project: &Project, id: &CaptureId) -> Result<Done> {
    let in_sink = project.store.remove(id).await;
    let path = project.check_path(id);
    let in_checks = match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => bail!("cannot delete {}: {err}", path.display()),
    };
    let mut lines = Vec::new();
    match (&in_sink, in_checks) {
        (Err(err), false) => bail!("cannot remove {id}: {err}"),
        (Ok(()), _) => lines.push(format!("removed {id} from the sink")),
        (Err(_), true) => {}
    }
    if in_checks {
        lines.push(format!("removed {}", path.display()));
    }
    Ok(Done {
        json: json!({"id": id, "removed_from_sink": in_sink.is_ok(), "removed_check": in_checks}),
        text: lines.join("\n"),
        code: 0,
    })
}
