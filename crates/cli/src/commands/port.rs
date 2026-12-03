//! `reproit port`: translates a check to a reworked API and replays it.
//!
//! A developer or an agent rewrites the recorded input (`--route` renames a
//! path prefix in every recorded request, `--set` changes one JSON pointer
//! in the capture, `--file` gives the whole edited capture). Changed calls
//! get new call keys. `--answer` fills in a call that replay stopped at
//! (decision 178). The ported check is kept only when replay accepts it,
//! and it stores every change, so the reviewer sees the translation. Port
//! writes through the pipeline of `keep` (`keep::expect` and
//! `keep::finish`): the new expected outcome masked as record masks it,
//! fresh random values, the scan, and the review list. It does not shrink.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_record::{Capture, PortChange, Ported, Verdict, decode_capture};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer::{self, Answer, quoted};
use crate::app::{Replay, ReplayFlags};
use crate::commands::check::{self, Decided};
use crate::commands::keep::{self, Shrink};
use crate::commands::{debug, print, review};
use crate::config::Project;
use crate::error::CliError;
use crate::sink::{self, Source};

#[derive(clap::Args, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Args {
    /// A capture or kept check ID.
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
    /// Answer the call where replay stopped: `--answer <call_key> <file>`.
    /// The file holds the result as a capture stores it, `{"ok": ...}` or
    /// `{"error": ...}`. An http call, an env read, and a database read
    /// where seeded replay stopped (`{"ok": {"rows": [...]}}`) take an
    /// answer. Give one for each call. An answer never replaces a recorded
    /// call.
    #[arg(long = "answer", num_args = 2, value_names = ["CALL_KEY", "FILE"])]
    #[serde(skip)]
    pub answers: Vec<String>,
    #[command(flatten)]
    #[serde(skip)]
    pub replay: ReplayFlags,
}

#[derive(Debug, Serialize)]
pub struct PortReport {
    pub id: String,
    pub verdict: Verdict,
    /// The verdict comes from seeded replay against a real database.
    pub seeded: bool,
    pub detail: String,
    pub changes: Vec<PortChange>,
    pub path: String,
    /// The stored fields of the kept check, for review, as `keep` lists them.
    pub fields: Vec<String>,
    /// The answered calls of the ported check.
    pub answered: Vec<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let replay = args.replay.prepare(&project)?;
    Ok(print(json, &port_one(&replay, args)?, |report| {
        let verdict = answer::verdict_text(report.verdict, report.seeded, &report.answered);
        let (id, path) = (&report.id, &report.path);
        println!("ported {id}: {verdict} -> {path}");
        for change in &report.changes {
            let (before, after) = (review::shown(&change.before), review::shown(&change.after));
            println!("  {}: {before} -> {after}", change.pointer);
        }
        review::print_fields(&report.fields);
    }))
}

pub fn port_one(replay: &Replay, args: &Args) -> Result<PortReport, CliError> {
    let id = &args.id;
    let (original, source) = sink::load(replay.project, id)?;
    let before = serde_json::to_value(&original).map_err(|e| CliError::capture(id, e))?;
    let mut ported = rebuild(&edited(&before, args, id)?, id)?;
    let mut answers = answer::read(&args.answers, &ported)?;
    if changes_of(&before, &ported).is_empty() && answers.is_empty() {
        return Err(CliError::Usage("the port changes nothing".into()));
    }
    let decided = replay_answered(replay, &mut ported, &mut answers)?;
    // The translation, before `expect` sets a new expected outcome: the
    // review list shows that outcome, and the changes show the edits.
    let changes = changes_of(&before, &ported);
    let holds = keep::expect(&mut ported, &decided, "ported", &command(args))?;
    answer::refuse_unused(&answers)?;
    ported.ported = Some(Ported {
        from: original.id.clone(),
        changes,
    });
    let (_, Comparison { verdict, detail }, seeded) = decided;
    // Not shrunk: the changes are pointers into the capture as ported, and
    // a shrink moves or drops them. `reproit keep` shrinks a ported check.
    let is_new = !matches!(source, Source::Kept(_));
    let (ported, path) = keep::finish(replay, &ported, holds, seeded, Shrink::No, is_new)?;
    Ok(PortReport {
        id: ported.id.to_string(),
        verdict,
        seeded,
        detail,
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

/// The capture as JSON with the edits of `args`: the file, the route
/// renames, and the `--set` values.
fn edited(before: &Value, args: &Args, id: &str) -> Result<Value, CliError> {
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
        let (pointer, value) = debug::split_set(setting, "<pointer>=<json>")?;
        let missing = || CliError::Usage(format!("--set: {pointer} is not in the capture"));
        *after.pointer_mut(pointer).ok_or_else(missing)? = value;
    }
    Ok(after)
}

/// Replays as `check` does. While replay stops at a call that an answer
/// fills, adds the answer and replays again. Each answer is used once, so
/// this replays at most once more than there are answers.
fn replay_answered(
    replay: &Replay,
    ported: &mut Capture,
    answers: &mut [Answer],
) -> Result<Decided, CliError> {
    let mut decided = check::decide(replay, ported, false)?;
    loop {
        let (end, comparison, _) = &decided;
        let stop = end.as_ref().and_then(ReplayEnd::unrecorded).cloned();
        let stopped = matches!(comparison.verdict, Verdict::Diverged | Verdict::Incomplete);
        let stop = stop.filter(|_| stopped);
        match stop {
            Some(stop) if answer::fill(ported, &stop, answers)? => {
                decided = check::decide(replay, ported, false)?;
            }
            _ => return Ok(decided),
        }
    }
}

/// The port command as given, so the printed one adds only the next answer.
fn command(args: &Args) -> String {
    let mut parts = vec![answer::port_command(&args.id, !args.replay.no_sandbox)];
    let file = args
        .file
        .iter()
        .map(|file| file.to_string_lossy().into_owned());
    let flags = (file.map(|file| ("--file", file)))
        .chain(args.routes.iter().map(|route| ("--route", route.clone())))
        .chain(args.set.iter().map(|set| ("--set", set.clone())));
    for (flag, value) in flags {
        parts.extend([flag.to_owned(), quoted(&value)]);
    }
    for pair in args.answers.chunks(2) {
        parts.push("--answer".into());
        parts.extend(pair.iter().map(|part| quoted(part)));
    }
    if args.replay.no_build {
        parts.push("--no-build".into());
    }
    parts.join(" ")
}

fn changes_of(before: &Value, ported: &Capture) -> Vec<PortChange> {
    diff(before, &serde_json::to_value(ported).unwrap_or(Value::Null))
}

/// Recomputes every call key and digest, then validates.
fn rebuild(value: &Value, id: &str) -> Result<Capture, CliError> {
    let mut capture: Capture =
        serde_json::from_value(value.clone()).map_err(|e| CliError::capture(id, e))?;
    let mut operations = vec![&mut capture.startup, &mut capture.target];
    operations.extend(capture.prefix.iter_mut().chain(&mut capture.children));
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
    capture.get_mut("target").into_iter().for_each(rename);
    Ok(())
}

/// Every leaf that differs, as JSON pointers, outside the fields the port
/// recomputes.
fn diff(before: &Value, after: &Value) -> Vec<PortChange> {
    let mut changes = Vec::new();
    diff_at("", before, after, &mut changes);
    let recomputed = |p: &str| p.ends_with("/call_key") || p.ends_with("/body_digest");
    changes.retain(|change| !recomputed(&change.pointer) && !change.pointer.starts_with("/ported"));
    changes
}

fn diff_at(pointer: &str, before: &Value, after: &Value, out: &mut Vec<PortChange>) {
    const NULL: Value = Value::Null;
    match (before, after) {
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
                let child = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                let (l, r) = (left.get(key), right.get(key));
                diff_at(&child, l.unwrap_or(&NULL), r.unwrap_or(&NULL), out);
            }
        }
        // An added or removed item, such as an answered effect, is one change.
        (Value::Array(left), Value::Array(right)) => {
            for index in 0..left.len().max(right.len()) {
                let (l, r) = (left.get(index), right.get(index));
                diff_at(
                    &format!("{pointer}/{index}"),
                    l.unwrap_or(&NULL),
                    r.unwrap_or(&NULL),
                    out,
                );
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
        let args = Args {
            id: "f-1".into(),
            routes: vec!["/todos=/tasks".into()],
            set: vec!["/target/input/body/value/title=\"a b\"".into()],
            answers: vec!["sha256:aa".into(), "paid answer.json".into()],
            replay: ReplayFlags {
                no_sandbox: true,
                no_build: true,
            },
            ..Args::default()
        };
        assert_eq!(
            command(&args),
            "reproit port f-1 --no-sandbox --route /todos=/tasks \
             --set '/target/input/body/value/title=\"a b\"' \
             --answer sha256:aa 'paid answer.json' --no-build"
        );
    }
}
