//! Answers for calls that have no recording (decision 178).
//!
//! When replay stops at a call that the capture does not hold, `check`,
//! `keep`, and `fix` name the call and print the `--answer` flag that fills
//! it in. The developer writes only the result. An
//! answer is checked against the call kind, is used only for its call key,
//! and never replaces a recorded call. Each answered effect is marked, so
//! every verdict of the check names the calls that the fix assumed.

use std::io::Read as _;
use std::path::PathBuf;

use reproit_engine::compare::ReplayEnd;
use reproit_engine::seed::{Table, answer_rows, answerable_read};
use reproit_engine::serve::Unrecorded;
use reproit_record::answer::{ANSWERED_KINDS, check, expected};
use reproit_record::limits::FRAME_BYTES;
use reproit_record::{Call, Capture, Effect, EffectKind, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::app::ReplayFlags;
use crate::error::CliError;

/// The call where replay stopped, as `check`, `keep`, and `fix` show it.
#[derive(Clone, Debug, Serialize)]
pub struct Stop {
    pub kind: EffectKind,
    /// What the call reaches: a URL, a variable name, a query.
    pub target: String,
    pub call_key: String,
    pub operation: String,
    /// The command that fills in the call, when its kind takes an answer.
    pub command: Option<String>,
    /// What the answer file holds, or why the call takes no answer.
    pub answer: String,
}

impl Stop {
    /// The stop of a `diverged` replay at a call with no recording, or of an
    /// `incomplete` seeded replay at a read of rows that the capture never
    /// read. `command` is the command so far, without the new answer.
    pub fn of(
        end: Option<&ReplayEnd>,
        verdict: Verdict,
        capture: &Capture,
        command: &str,
    ) -> Option<Stop> {
        let stopped = end.and_then(ReplayEnd::unrecorded);
        let stopped =
            stopped.filter(|_| matches!(verdict, Verdict::Diverged | Verdict::Incomplete));
        let Unrecorded {
            operation,
            call,
            table,
        } = stopped?;
        let (kind, call_key) = (call.kind(), call.key());
        let summary = call.summary();
        let target = summary
            .strip_prefix(&format!("{kind} "))
            .unwrap_or(&summary);
        let held = recorded_in(capture, &call_key).is_some();
        let named = capture.operations().find(|op| op.id == *operation);
        let (answerable, answer) = match (held, named.is_some()) {
            (true, _) => (
                false,
                "the capture already holds this call, and the app made it once more".into(),
            ),
            (_, false) => (
                false,
                "the capture does not hold this operation, so it takes no answer".into(),
            ),
            _ => advice(call, table.as_ref()),
        };
        Some(Stop {
            kind,
            target: target.to_owned(),
            command: answerable.then(|| format!("{command} --answer {call_key} <file>")),
            call_key,
            operation: named.map_or(operation.to_string(), |op| {
                format!("{} ({})", op.id, op.name)
            }),
            answer,
        })
    }

    /// The lines of `stop` that follow a message.
    pub fn after(stop: Option<&Stop>) -> String {
        stop.map(|stop| format!("\n{}", stop.lines().join("\n")))
            .unwrap_or_default()
    }

    pub fn lines(&self) -> Vec<String> {
        let (kind, target, operation) = (self.kind, &self.target, &self.operation);
        let mut lines = vec![
            format!("unrecorded {kind} call in operation {operation}: {target}"),
            format!("call_key: {}", self.call_key),
        ];
        match &self.command {
            Some(command) => {
                lines.push(format!("answer it: {command}"));
                lines.push(format!("<file>: {}", self.answer));
            }
            None => lines.push(self.answer.clone()),
        }
        lines
    }
}

/// Whether the call takes an answer, and what the answer file holds or why
/// it takes none.
fn advice(call: &Call, table: Option<&Table>) -> (bool, String) {
    let kind = call.kind();
    match (kind, table) {
        (EffectKind::Database, Some(_)) if !answerable_read(call) => (
            false,
            "a write takes no answer: seeded replay runs it against the seeded rows".into(),
        ),
        (EffectKind::Database, Some(table)) => {
            let columns = table.columns.iter().filter(|c| !c.generated);
            let columns: Vec<&str> = columns.map(|c| c.name.as_str()).collect();
            let key = table.primary_key.as_deref().unwrap_or_default().join(", ");
            let (name, columns) = (&table.name, columns.join(", "));
            let rows = format!("Table {name} has columns {columns}, and primary key {key}");
            (true, format!("{}. {rows}", expected(kind)))
        }
        (EffectKind::Database, None) => (
            false,
            "a database call takes rows only where seeded replay stops at a read".into(),
        ),
        _ => (ANSWERED_KINDS.contains(&kind), expected(kind)),
    }
}

/// The start of a `reproit <verb>` command for a check of `id`: `keep`, which
/// saves the answered check, or `fix`, which only replays it.
pub fn command(verb: &str, id: &str, sandboxed: bool) -> String {
    let sandbox = if sandboxed { "" } else { " --no-sandbox" };
    format!("reproit {verb} {}{sandbox}", quoted(id))
}

/// The command as given, with its `flags` and `--answer` pairs, so the
/// printed one adds only the next answer.
pub fn repeated<'a>(
    verb: &str,
    id: &str,
    replay: &ReplayFlags,
    flags: impl Iterator<Item = (&'a str, &'a String)>,
    answers: &[String],
) -> String {
    let mut parts = vec![command(verb, id, !replay.no_sandbox)];
    for (flag, value) in flags {
        parts.extend([flag.to_owned(), quoted(value)]);
    }
    for pair in answers.chunks(2) {
        parts.push("--answer".into());
        parts.extend(pair.iter().map(|part| quoted(part)));
    }
    if replay.no_build {
        parts.push("--no-build".into());
    }
    parts.join(" ")
}

/// An argument as a POSIX shell reads it back.
pub fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_./=:@%+,-".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// One `--answer <call_key> <file>`, read and not yet used.
pub struct Answer {
    pub call_key: String,
    pub file: PathBuf,
    result: Value,
    used: bool,
}

/// Reads each `--answer` pair. A call key that is not valid, given twice,
/// or recorded in the capture is refused before any replay.
pub fn read(pairs: &[String], capture: &Capture) -> Result<Vec<Answer>, CliError> {
    let mut answers: Vec<Answer> = Vec::new();
    for pair in pairs.chunks(2) {
        let [call_key, file] = pair else {
            return Err(CliError::Usage("--answer needs <call_key> <file>".into()));
        };
        let usage = |reason: String| CliError::Usage(format!("--answer {call_key}: {reason}"));
        let hex = call_key.strip_prefix("sha256:").unwrap_or_default();
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(usage(
                "a call key is sha256: and 64 lowercase hex digits".into(),
            ));
        }
        if answers.iter().any(|answer| &answer.call_key == call_key) {
            return Err(usage("the call key is given twice".into()));
        }
        refuse_recorded(capture, call_key)?;
        let file = PathBuf::from(file);
        let result = read_json(&file).map_err(usage)?;
        let call_key = call_key.clone();
        answers.push(Answer {
            call_key,
            file,
            result,
            used: false,
        });
    }
    Ok(answers)
}

/// At most one frame, because the replay server sends the result in one.
fn read_json(file: &PathBuf) -> Result<Value, String> {
    let shown = file.display();
    let opened = std::fs::File::open(file).map_err(|e| format!("{shown}: {e}"))?;
    let mut bytes = Vec::new();
    let limit = FRAME_BYTES as u64 + 1;
    let read = opened.take(limit).read_to_end(&mut bytes);
    read.map_err(|e| format!("{shown}: {e}"))?;
    if bytes.len() > FRAME_BYTES {
        return Err(format!("{shown} is above {FRAME_BYTES} bytes"));
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("{shown} is not JSON: {e}"))
}

/// Adds the answer for the call where replay stopped, as the next effect of
/// its operation. False when no unused answer has the call key.
pub fn fill(
    capture: &mut Capture,
    stop: &Unrecorded,
    answers: &mut [Answer],
) -> Result<bool, CliError> {
    let call_key = stop.call.key();
    let unused = answers
        .iter_mut()
        .find(|a| a.call_key == call_key && !a.used);
    let Some(answer) = unused else {
        return Ok(false);
    };
    let file = answer.file.display();
    let refused = |reason: String| CliError::Usage(format!("--answer {call_key} {file}: {reason}"));
    check(&stop.call, &answer.result).map_err(refused)?;
    refuse_recorded(capture, &call_key)?;
    // Rows become seed rows, checked against the table where seeded replay
    // stopped. Strict replay never serves them (see `Matcher::new`).
    let result = match (&stop.call, &stop.table) {
        (Call::Database { .. }, Some(table)) => {
            answer_rows(capture, table, &stop.call, &answer.result).map_err(refused)?
        }
        (Call::Database { .. }, None) => return Err(refused(advice(&stop.call, None).1)),
        _ => answer.result.clone(),
    };
    let operation = capture.operations_mut().find(|op| op.id == stop.operation);
    let missing = || refused(format!("the capture has no operation {}", stop.operation));
    let operation = operation.ok_or_else(missing)?;
    let seq = u32::try_from(operation.effects.len()).map_err(|e| refused(e.to_string()))?;
    let mut effect = Effect::new(seq, stop.call.clone(), result);
    effect.answered = true;
    operation.effects.push(effect);
    answer.used = true;
    Ok(true)
}

/// An answer that replay never asked for proves nothing, so it is refused.
pub fn refuse_unused(answers: &[Answer]) -> Result<(), CliError> {
    match answers.iter().find(|answer| !answer.used) {
        Some(answer) => Err(CliError::Usage(format!(
            "--answer {}: replay did not stop at this call. An answer fills in only the call \
             where replay stopped",
            answer.call_key
        ))),
        None => Ok(()),
    }
}

/// An answer never replaces or shadows a recorded call.
fn refuse_recorded(capture: &Capture, call_key: &str) -> Result<(), CliError> {
    match recorded_in(capture, call_key) {
        Some(operation) => Err(CliError::Usage(format!(
            "--answer {call_key}: operation {operation} already has a recording of this call. An \
             answer never replaces a recorded call"
        ))),
        None => Ok(()),
    }
}

fn recorded_in(capture: &Capture, call_key: &str) -> Option<String> {
    let mut operations = capture.operations();
    let holds = |op: &&reproit_record::Operation| op.effects.iter().any(|e| e.call_key == call_key);
    operations.find(holds).map(|op| op.id.to_string())
}

/// The answered calls of a capture, for example `POST payments.test/charge`.
pub fn answered(capture: &Capture) -> Vec<String> {
    let effects = capture.operations().flat_map(|op| &op.effects);
    effects
        .filter(|e| e.answered)
        .map(|e| label(&e.call))
        .collect()
}

fn label(call: &Call) -> String {
    match call {
        Call::Http { method, url, .. } => {
            let url = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
            let url = url.split(['?', '#']).next().unwrap_or_default();
            format!("{} {url}", method.to_ascii_uppercase())
        }
        other => other.shape(),
    }
}

/// A verdict with its notes: `fixed (seeded, 1 answered call: POST
/// payments.test/charge)`.
pub fn verdict_text(verdict: Verdict, seeded: bool, answered: &[String]) -> String {
    let mut notes = Vec::new();
    if seeded {
        notes.push("seeded".to_owned());
    }
    if !answered.is_empty() {
        let (count, plural) = (answered.len(), if answered.len() == 1 { "" } else { "s" });
        notes.push(format!(
            "{count} answered call{plural}: {}",
            answered.join(", ")
        ));
    }
    if notes.is_empty() {
        return verdict.as_str().to_owned();
    }
    format!("{verdict} ({})", notes.join(", "))
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, OperationId};
    use serde_json::json;

    use super::*;

    /// A failure whose target `h1` read `SHOP`, and the http call that its
    /// fix makes, which the capture does not hold.
    fn capture() -> (Capture, Unrecorded) {
        let outcome = json!({"status": 500, "headers": [], "body": {"encoding": "empty"},
            "body_digest": Body::Empty.digest(), "error": null});
        let env = Effect::new(
            0,
            Call::Env {
                name: "SHOP".into(),
            },
            json!({"ok": {"value": "x"}}),
        );
        let operation = |id: &str, kind: &str, effects: Value| {
            json!({"id": id, "name": "POST /orders", "parent": null, "kind": kind,
                "input": {}, "effects": effects, "outcome": outcome})
        };
        let target = operation("h1", "task", json!([env]));
        let capture = serde_json::from_value(json!({"id": "f-1", "label": "failure",
            "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
            "captured_at_ms": 0, "replayability": {"state": "complete"},
            "startup": operation("startup", "startup", json!([])), "prefix": [],
            "target": target, "expected": outcome, "children": [], "ported": null}));
        let call = Call::Http {
            method: "POST".into(),
            url: "http://payments.test/charge?amount=5".into(),
            headers: vec![],
            body: Body::Empty,
        };
        let operation = OperationId::try_from("h1".to_owned()).unwrap();
        let stop = Unrecorded {
            operation,
            call,
            table: None,
        };
        (capture.unwrap(), stop)
    }

    fn answers(dir: &std::path::Path, pairs: &[(&str, Value)]) -> Vec<String> {
        let mut flags = Vec::new();
        for (index, (key, value)) in pairs.iter().enumerate() {
            let file = dir.join(format!("{index}.json"));
            std::fs::write(&file, value.to_string()).unwrap();
            flags.extend([(*key).to_owned(), file.display().to_string()]);
        }
        flags
    }

    #[test]
    fn an_answer_fills_only_its_call_once_and_is_marked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut capture, stop) = capture();
        let key = stop.call.key();
        let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
        let other = format!("sha256:{}", "0".repeat(64));
        let flags = answers(dir.path(), &[(&key, paid), (&other, json!({"error": "x"}))]);
        let mut read = read(&flags, &capture).unwrap();
        assert!(fill(&mut capture, &stop, &mut read).unwrap());
        let added = capture.target.effects.last().unwrap();
        assert_eq!(
            (added.seq, added.answered, &added.call_key),
            (1, true, &key)
        );
        assert!(reproit_record::encode::validate(&capture).is_ok());
        assert_eq!(answered(&capture), ["POST payments.test/charge"]);
        // Used once: the same call again is not filled.
        assert!(!fill(&mut capture, &stop, &mut read).unwrap());
        let unused = refuse_unused(&read).unwrap_err().to_string();
        assert!(
            unused.contains(&other) && unused.contains("did not stop"),
            "{unused}"
        );
    }

    #[test]
    fn a_wrong_answer_is_refused_and_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut capture, stop) = capture();
        let key = stop.call.key();
        let flags = answers(dir.path(), &[(&key, json!({"ok": {"value": "paid"}}))]);
        let mut read = read(&flags, &capture).unwrap();
        let refused = fill(&mut capture, &stop, &mut read)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("an http answer must be"), "{refused}");
        assert_eq!(capture.target.effects.len(), 1);
    }

    #[test]
    fn bad_answer_flags_are_refused_before_replay() {
        let dir = tempfile::tempdir().unwrap();
        let (capture, stop) = capture();
        let key = stop.call.key();
        let ok = json!({"ok": {"value": "x"}});
        let refused = |pairs: &[(&str, Value)]| {
            let flags = answers(dir.path(), pairs);
            read(&flags, &capture).err().unwrap().to_string()
        };
        assert!(refused(&[("k", ok.clone())]).contains("64 lowercase hex"));
        let twice = refused(&[(&key, ok.clone()), (&key, ok.clone())]);
        assert!(twice.contains("given twice"), "{twice}");
        let recorded = capture.target.effects[0].call_key.clone();
        let shadow = refused(&[(&recorded, ok)]);
        assert!(shadow.contains("already has a recording"), "{shadow}");
        // A file of one frame is read, and one byte more is refused.
        let file = dir.path().join("big.json");
        let at_limit = format!("\"{}\"", "a".repeat(FRAME_BYTES - 2));
        std::fs::write(&file, &at_limit).unwrap();
        assert!(read_json(&file).is_ok());
        std::fs::write(&file, format!("{at_limit} ")).unwrap();
        assert!(read_json(&file).unwrap_err().contains("above"));
    }

    #[test]
    fn the_stop_prints_the_exact_command_for_an_answerable_call() {
        let (capture, stop) = capture();
        let key = stop.call.key();
        let end = ReplayEnd::Diverged(reproit_engine::serve::Divergence {
            reason: "http".into(),
            unrecorded: Some(stop.clone()),
        });
        let port = command("keep", "f-1", true);
        let shown = Stop::of(Some(&end), Verdict::Diverged, &capture, &port).unwrap();
        let command = format!("reproit keep f-1 --answer {key} <file>");
        assert_eq!(shown.command.as_deref(), Some(command.as_str()));
        assert_eq!(shown.operation, "h1 (POST /orders)");
        assert!(shown.lines().contains(&format!("answer it: {command}")));
        // Only a `diverged` verdict has a stop.
        assert!(Stop::of(Some(&end), Verdict::Fixed, &capture, &port).is_none());
        // A call that the capture already holds takes no answer.
        let mut held = capture.clone();
        let again = Effect::new(1, stop.call.clone(), json!({"ok": {}}));
        held.target.effects.push(again);
        let shown = Stop::of(Some(&end), Verdict::Diverged, &held, &port).unwrap();
        assert!(shown.command.is_none());
    }

    #[test]
    fn verdicts_name_their_answered_calls() {
        assert_eq!(verdict_text(Verdict::Fixed, false, &[]), "fixed");
        let one = ["POST payments/charge".to_owned()];
        let text = verdict_text(Verdict::Fixed, false, &one);
        assert_eq!(text, "fixed (1 answered call: POST payments/charge)");
        let two = [one[0].clone(), "env PAYMENTS_URL".to_owned()];
        assert_eq!(
            verdict_text(Verdict::Fixed, true, &two),
            "fixed (seeded, 2 answered calls: POST payments/charge, env PAYMENTS_URL)"
        );
    }

    #[test]
    fn arguments_are_quoted_for_the_shell() {
        assert_eq!(quoted("sha256:ab"), "sha256:ab");
        assert_eq!(quoted("/a/b=c"), "/a/b=c");
        assert_eq!(quoted("my answer.json"), "'my answer.json'");
        assert_eq!(quoted("it's"), r"'it'\''s'");
        assert_eq!(quoted(""), "''");
    }
}
