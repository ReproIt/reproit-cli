//! `reproit port`: translates a check to a reworked API and replays it.
//!
//! A developer or an agent rewrites the recorded input (`--route` renames a
//! path prefix in every recorded request, `--set` changes one JSON pointer
//! in the capture, `--file` gives the whole edited capture). Changed calls
//! get new call keys. The ported check is kept only when replay accepts it,
//! and it stores every change, so the reviewer sees the translation.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use reproit_engine::compare::compare;
use reproit_record::{Capture, PortChange, Ported, Verdict, decode_capture};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::{self, ReplayFlags, ReplayOptions};
use crate::commands::{keep, print_json};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

#[derive(clap::Args, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Args {
    pub id: String,
    /// Rename a path prefix in every recorded request: `/todos=/tasks`.
    #[arg(long = "route")]
    pub routes: Vec<String>,
    /// Set one value: `<json pointer>=<json>`, for example
    /// `/target/input/body/value/title="x"`.
    #[arg(long = "set")]
    pub set: Vec<String>,
    /// The whole edited capture as a JSON file.
    #[arg(long)]
    #[serde(skip)]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    #[serde(skip)]
    pub replay: ReplayFlags,
}

#[derive(Debug, Serialize)]
pub struct PortReport {
    pub id: String,
    pub verdict: Verdict,
    pub detail: String,
    pub changes: Vec<PortChange>,
    pub path: String,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let options = args.replay.prepare(&project)?;
    let report = port_one(&project, args, &options)?;
    if json {
        print_json(&report);
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "ported {} ({}) -> {}",
        report.id, report.verdict, report.path
    );
    for change in &report.changes {
        println!(
            "  {}: {} -> {}",
            change.pointer, change.before, change.after
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub fn port_one(
    project: &Project,
    args: &Args,
    options: &ReplayOptions,
) -> Result<PortReport, CliError> {
    let id = &args.id;
    let (original, _) = sink::load(project, id)?;
    let before = serde_json::to_value(&original).map_err(|e| CliError::capture(id, e))?;
    let mut after = match &args.file {
        Some(path) => {
            let text = std::fs::read(path).map_err(|e| CliError::io(path.display(), &e))?;
            serde_json::from_slice(&text).map_err(|e| CliError::capture(id, e))?
        }
        None => before.clone(),
    };
    for rename in &args.routes {
        rename_route(&mut after, rename)?;
    }
    for setting in &args.set {
        set_pointer(&mut after, setting)?;
    }
    let mut ported = rebuild(&after, id)?;
    let changes = diff(
        &before,
        &serde_json::to_value(&ported).unwrap_or(Value::Null),
    );
    if changes.is_empty() {
        return Err(CliError::Usage("the port changes nothing".into()));
    }
    ported.ported = Some(Ported {
        from: original.id.clone(),
        changes: changes.clone(),
    });
    let end = app::replay(project, &ported, options)?;
    let comparison = compare(&ported, &end, &project.config.compare.ignore);
    let (verdict, detail) = (comparison.verdict, comparison.detail);
    if matches!(verdict, Verdict::Stale | Verdict::Diverged) {
        return Err(CliError::capture(
            id,
            format!("not ported: replay gives {verdict}: {detail}"),
        ));
    }
    let findings = keep::scan(&ported);
    if !findings.is_empty() {
        let reason = format!("it holds data that looks secret:\n{}", findings.join("\n"));
        return Err(CliError::capture(id, reason));
    }
    let path = sink::write_kept(project, &ported)?.display().to_string();
    Ok(PortReport {
        id: ported.id.to_string(),
        verdict,
        detail,
        changes,
        path,
    })
}

/// Recomputes every call key and digest, then validates.
fn rebuild(value: &Value, id: &str) -> Result<Capture, CliError> {
    let mut capture: Capture =
        serde_json::from_value(value.clone()).map_err(|e| CliError::capture(id, e))?;
    let operations = std::iter::once(&mut capture.startup)
        .chain(capture.prefix.iter_mut())
        .chain(std::iter::once(&mut capture.target))
        .chain(capture.children.iter_mut());
    for operation in operations {
        for effect in &mut operation.effects {
            effect.call_key = effect.call.key();
        }
        operation.outcome.body_digest = operation.outcome.body.digest();
    }
    capture.expected.body_digest = capture.expected.body.digest();
    let bytes = serde_json::to_vec(&capture).map_err(|e| CliError::capture(id, e))?;
    decode_capture(&bytes).map_err(|e| CliError::capture(id, e))
}

/// `OLD=NEW` on the path of every recorded request, at a segment boundary.
fn rename_route(capture: &mut Value, rename: &str) -> Result<(), CliError> {
    let (old, new) = rename
        .split_once('=')
        .filter(|(old, new)| old.starts_with('/') && new.starts_with('/'))
        .ok_or_else(|| CliError::Usage(format!("--route {rename:?}: expected /old=/new")))?;
    let rename = |operation: &mut Value| {
        if operation["kind"] == "http"
            && let Some(Value::String(path)) = operation.pointer_mut("/input/path")
            && let Some(rest) = path.strip_prefix(old)
            && (rest.is_empty() || rest.starts_with(['/', '?']))
        {
            *path = format!("{new}{rest}");
        }
    };
    if let Some(Value::Array(prefix)) = capture.get_mut("prefix") {
        prefix.iter_mut().for_each(rename);
    }
    if let Some(target) = capture.get_mut("target") {
        rename(target);
    }
    Ok(())
}

fn set_pointer(capture: &mut Value, setting: &str) -> Result<(), CliError> {
    let (pointer, json) = setting
        .split_once('=')
        .ok_or_else(|| CliError::Usage(format!("--set {setting:?}: expected <pointer>=<json>")))?;
    let value: Value = serde_json::from_str(json)
        .map_err(|e| CliError::Usage(format!("--set {setting:?}: the value is not JSON: {e}")))?;
    let slot = capture
        .pointer_mut(pointer)
        .ok_or_else(|| CliError::Usage(format!("--set: {pointer} is not in the capture")))?;
    *slot = value;
    Ok(())
}

/// Every leaf that differs, as JSON pointers, outside the fields the port
/// recomputes.
fn diff(before: &Value, after: &Value) -> Vec<PortChange> {
    let mut changes = Vec::new();
    diff_at("", before, after, &mut changes);
    changes.retain(|change| {
        let pointer = &change.pointer;
        !pointer.ends_with("/call_key")
            && !pointer.ends_with("/body_digest")
            && !pointer.starts_with("/ported")
    });
    changes
}

fn diff_at(pointer: &str, before: &Value, after: &Value, out: &mut Vec<PortChange>) {
    match (before, after) {
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
                let child = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                let (l, r) = (left.get(key), right.get(key));
                diff_at(
                    &child,
                    l.unwrap_or(&Value::Null),
                    r.unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (l, r)) in left.iter().zip(right).enumerate() {
                diff_at(&format!("{pointer}/{index}"), l, r, out);
            }
        }
        (left, right) if left != right => out.push(PortChange {
            pointer: pointer.to_owned(),
            before: left.clone(),
            after: right.clone(),
        }),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn route_rename_respects_segments() {
        let mut capture = json!({
            "prefix": [{"kind": "http", "input": {"path": "/todos/1"}}],
            "target": {"kind": "http", "input": {"path": "/todosx"}},
        });
        rename_route(&mut capture, "/todos=/tasks").unwrap();
        assert_eq!(capture["prefix"][0]["input"]["path"], "/tasks/1");
        assert_eq!(capture["target"]["input"]["path"], "/todosx");
        assert!(rename_route(&mut capture, "todos=tasks").is_err());
    }

    #[test]
    fn diff_lists_changed_leaves() {
        let before = json!({"a": {"b": 1, "call_key": "x"}, "c": [1, 2]});
        let after = json!({"a": {"b": 2, "call_key": "y"}, "c": [1, 3]});
        let pointers: Vec<String> = diff(&before, &after)
            .into_iter()
            .map(|c| c.pointer)
            .collect();
        assert_eq!(pointers, ["/a/b", "/c/1"]);
    }
}
