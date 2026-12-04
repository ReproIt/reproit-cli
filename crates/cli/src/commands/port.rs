//! The port of `reproit keep`: `--route`, `--set`, and `--file` translate a
//! check to a reworked API, and `--answer` fills in a call that replay
//! stopped at (decision 178). Changed calls get new call keys. The port is
//! kept through `keep::expect` and `keep::finish` with every change stored,
//! so the reviewer sees the translation. It does not shrink.

use std::collections::BTreeSet;
use std::path::PathBuf;

use reproit_record::{Capture, PortChange, Ported, Verdict, decode_capture};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer;
use crate::app::{Replay, ReplayFlags};
use crate::commands::keep::{self, Shrink};
use crate::commands::{fix, fresh, review};
use crate::error::CliError;
use crate::sink::{self, Source};

/// The edits of a port. `keep` ports a check when any of them is given.
#[derive(clap::Args, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Edits {
    /// Port: rename a path prefix in every recorded request: `/todos=/tasks`.
    #[arg(long = "route")]
    pub routes: Vec<String>,
    /// Port: set one value of the capture: `<json pointer>=<json>`, for
    /// example `/target/input/body/value/title="x"`. `fix --set` takes the
    /// same form.
    #[arg(long = "set")]
    pub set: Vec<String>,
    /// Port: the whole edited capture as a JSON file.
    #[arg(long)]
    #[serde(skip)]
    pub file: Option<PathBuf>,
    /// Answer the call where replay stopped: `--answer <call_key> <file>`.
    /// The file holds the result as a capture stores it, `{"ok": ...}` or
    /// `{"error": ...}`. An http call, an env read, and a database read
    /// where seeded replay stopped (`{"ok": {"rows": [...]}}`) take an
    /// answer. Give one for each call. An answer never replaces a recorded
    /// call.
    #[arg(long = "answer", num_args = 2, value_names = ["CALL_KEY", "FILE"])]
    #[serde(skip)]
    pub answers: Vec<String>,
}

impl Edits {
    pub fn any(&self) -> bool {
        let Edits {
            routes,
            set,
            file,
            answers,
        } = self;
        !routes.is_empty() || !set.is_empty() || file.is_some() || !answers.is_empty()
    }
}

#[derive(Debug, Serialize)]
pub struct PortReport {
    pub id: String,
    pub verdict: Verdict,
    pub seeded: bool,
    pub detail: String,
    pub changes: Vec<PortChange>,
    pub path: String,
    pub fields: Vec<String>,
    pub answered: Vec<String>,
}

pub fn print_report(report: &PortReport) {
    let verdict = answer::verdict_text(report.verdict, report.seeded, &report.answered);
    println!("ported {}: {verdict} -> {}", report.id, report.path);
    for change in &report.changes {
        let (before, after) = (review::shown(&change.before), review::shown(&change.after));
        println!("  {}: {before} -> {after}", change.pointer);
    }
    review::print_fields(&report.fields);
}

pub fn port_one(
    replay: &Replay,
    id: &str,
    edits: &Edits,
    flags: &ReplayFlags,
) -> Result<PortReport, CliError> {
    let (original, source) = sink::load(replay.project, id)?;
    let before = serde_json::to_value(&original).map_err(|e| CliError::capture(id, e))?;
    let mut ported = rebuild(&edited(&before, edits, id)?, id)?;
    let mut answers = answer::read(&edits.answers, &ported)?;
    if changes_of(&before, &ported).is_empty() && answers.is_empty() {
        return Err(CliError::Usage("the port changes nothing".into()));
    }
    let decided = fix::replay_answered(replay, &mut ported, &mut answers)?;
    // The changes come before `expect` sets a new expected outcome, which
    // the review list shows.
    let changes = changes_of(&before, &ported);
    let holds = keep::expect(&mut ported, &decided, "ported", &command(id, edits, flags))?;
    answer::refuse_unused(&answers)?;
    ported.ported = Some(Ported {
        from: original.id.clone(),
        changes,
    });
    // Not shrunk: a shrink moves or drops the places that the changes name.
    let is_new = !matches!(source, Source::Kept(_));
    let (seeded, comparison) = (decided.2, decided.1);
    let (ported, path) = keep::finish(replay, &ported, holds, seeded, Shrink::No, is_new)?;
    Ok(PortReport {
        id: ported.id.to_string(),
        verdict: comparison.verdict,
        seeded,
        detail: comparison.detail,
        // From the written check: fresh values replaced the recorded ones.
        changes: ported
            .ported
            .as_ref()
            .map(|p| p.changes.clone())
            .unwrap_or_default(),
        path: path.display().to_string(),
        fields: review::stored_fields(&ported),
        answered: answer::answered(&ported),
    })
}

/// The capture as JSON with the file, the route renames, and the `--set`
/// values.
fn edited(before: &Value, edits: &Edits, id: &str) -> Result<Value, CliError> {
    let mut after = match &edits.file {
        Some(path) => {
            let text = std::fs::read(path).map_err(|e| CliError::io(path.display(), &e))?;
            serde_json::from_slice(&text).map_err(|e| CliError::capture(id, e))?
        }
        None => before.clone(),
    };
    for rename in &edits.routes {
        rename_route(&mut after, rename)?;
    }
    set_values(&mut after, &edits.set)?;
    Ok(after)
}

/// `capture` with each `--set` value, for `fix --set`. With none it is
/// returned as it is.
pub fn with_set(capture: Capture, set: &[String]) -> Result<Capture, CliError> {
    if set.is_empty() {
        return Ok(capture);
    }
    let id = capture.id.to_string();
    let mut value = serde_json::to_value(&capture).map_err(|e| CliError::capture(&id, e))?;
    set_values(&mut value, set)?;
    rebuild(&value, &id)
}

/// Each `--set <json pointer>=<json>` of `keep` and `fix`, on the capture
/// as JSON.
fn set_values(capture: &mut Value, set: &[String]) -> Result<(), CliError> {
    for setting in set {
        let error = |why: String| CliError::Usage(format!("--set {setting:?}: {why}"));
        let (pointer, json) = setting
            .split_once('=')
            .ok_or_else(|| error("expected <json pointer>=<json>".into()))?;
        let value = serde_json::from_str(json);
        let value = value.map_err(|e| error(format!("the value is not JSON: {e}")))?;
        let slot = capture.pointer_mut(pointer);
        *slot.ok_or_else(|| error(format!("{pointer} is not in the capture")))? = value;
    }
    Ok(())
}

/// The keep command as given, so the printed one adds only the next answer.
fn command(id: &str, edits: &Edits, flags: &ReplayFlags) -> String {
    let file = edits
        .file
        .as_ref()
        .map(|file| file.to_string_lossy().into_owned());
    let named = (file.iter().map(|file| ("--file", file)))
        .chain(edits.routes.iter().map(|route| ("--route", route)))
        .chain(edits.set.iter().map(|set| ("--set", set)));
    answer::repeated("keep", id, flags, named, &edits.answers)
}

fn changes_of(before: &Value, ported: &Capture) -> Vec<PortChange> {
    diff(before, &serde_json::to_value(ported).unwrap_or(Value::Null))
}

/// Recomputes every call key and digest, then validates.
fn rebuild(value: &Value, id: &str) -> Result<Capture, CliError> {
    let mut capture: Capture =
        serde_json::from_value(value.clone()).map_err(|e| CliError::capture(id, e))?;
    fresh::rekey(&mut capture);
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
    capture.get_mut("target").into_iter().for_each(rename);
    Ok(())
}

/// Every leaf that differs, as JSON pointers, outside the fields the port
/// recomputes. An added or removed item (an answered effect) is one change.
fn diff(before: &Value, after: &Value) -> Vec<PortChange> {
    let mut changes = Vec::new();
    diff_at("", before, after, &mut changes);
    let recomputed = |p: &str| p.ends_with("/call_key") || p.ends_with("/body_digest");
    changes.retain(|change| !recomputed(&change.pointer) && !change.pointer.starts_with("/ported"));
    changes
}

fn diff_at(pointer: &str, before: &Value, after: &Value, out: &mut Vec<PortChange>) {
    const NULL: Value = Value::Null;
    let children: Vec<(String, Option<&Value>, Option<&Value>)> = match (before, after) {
        (Value::Object(left), Value::Object(right)) => {
            let keys = left.keys().chain(right.keys()).collect::<BTreeSet<_>>();
            let escaped = |key: &str| key.replace('~', "~0").replace('/', "~1");
            keys.into_iter()
                .map(|k| (escaped(k), left.get(k), right.get(k)))
                .collect()
        }
        (Value::Array(left), Value::Array(right)) => (0..left.len().max(right.len()))
            .map(|index| (index.to_string(), left.get(index), right.get(index)))
            .collect(),
        (left, right) if left != right => {
            let (before, after) = (left.clone(), right.clone());
            return out.push(PortChange {
                pointer: pointer.to_owned(),
                before,
                after,
            });
        }
        _ => return,
    };
    for (key, l, r) in children {
        diff_at(
            &format!("{pointer}/{key}"),
            l.unwrap_or(&NULL),
            r.unwrap_or(&NULL),
            out,
        );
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
    fn set_takes_json_pointers() {
        let mut capture = json!({"target": {"effects": [{"result": {"ok": 1}}]}});
        let set = |texts: &[&str], capture: &mut Value| {
            let set: Vec<String> = texts.iter().map(|text| (*text).to_owned()).collect();
            set_values(capture, &set)
        };
        set(&["/target/effects/0/result={\"ok\":2}"], &mut capture).unwrap();
        assert_eq!(capture["target"]["effects"][0]["result"], json!({"ok": 2}));
        assert!(set(&["/target/effects/1/result=1"], &mut capture).is_err());
        assert!(set(&["/target/effects/0/result=not json"], &mut capture).is_err());
        assert!(set(&["/target/effects/0/result"], &mut capture).is_err());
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
        // An added effect is one change, with nothing before it.
        let added = diff(&json!({"e": [1]}), &json!({"e": [1, {"answered": true}]}));
        assert_eq!(added.len(), 1);
        assert_eq!(
            (added[0].pointer.as_str(), &added[0].before),
            ("/e/1", &Value::Null)
        );
    }

    /// The printed command repeats the port as given and adds the answer.
    #[test]
    fn the_printed_port_command_repeats_every_flag() {
        let edits = Edits {
            routes: vec!["/todos=/tasks".into()],
            set: vec!["/target/input/body/value/title=\"a b\"".into()],
            answers: vec!["sha256:aa".into(), "paid answer.json".into()],
            ..Edits::default()
        };
        let flags = ReplayFlags {
            no_sandbox: true,
            no_build: true,
        };
        assert_eq!(
            command("f-1", &edits, &flags),
            "reproit keep f-1 --no-sandbox --route /todos=/tasks \
             --set '/target/input/body/value/title=\"a b\"' \
             --answer sha256:aa 'paid answer.json' --no-build"
        );
    }
}
