//! Answers for calls that have no recording (decision 178). An answer is checked against the
//! call kind, is used only for its call key, and never replaces a recorded call. Each answered
//! effect is marked, so every verdict names the calls that the fix assumed.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use reproit_engine::compare::ReplayEnd;
use reproit_engine::seed::mongodb::answer_documents;
use reproit_engine::seed::{Unread, answer_result, answer_rows, answerable_read, result_columns};
use reproit_engine::serve::Unrecorded;
use reproit_record::answer::{ANSWERED_KINDS, check, expected};
use reproit_record::limits::FRAME_BYTES;
use reproit_record::{Call, Capture, Effect, EffectKind, Operation, OperationId, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::app::ReplayFlags;
use crate::commands::check::Decided;
use crate::error::CliError;

/// The call where replay stopped, as `check`, `keep`, and `reproit <id>` show it.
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
        let unproven = matches!(verdict, Verdict::Diverged | Verdict::Incomplete);
        let stop = end.and_then(ReplayEnd::deciding).filter(|_| unproven)?;
        let (operation, call) = (&stop.operation, &stop.call);
        let (kind, call_key, summary) = (call.kind(), call.key(), call.summary());
        let prefix = format!("{kind} ");
        let target = summary.strip_prefix(&prefix).unwrap_or(&summary);
        let named = capture.operations().find(|op| op.id == *operation);
        let shown = |op: &Operation| format!("{} ({})", op.id, crate::commands::masked(&op.name));
        let no = |why: &str| (false, why.to_owned());
        // Only the same operation makes a call once more (decision 272).
        let held = recorded_in(capture, Some(operation), &call_key).is_some();
        let new = |(y, f): (bool, String)| (y, format!("the call is new in this operation. {f}"));
        let (answerable, answer) = match (held, named.is_some(), kind == EffectKind::Env) {
            (_, false, _) => no("the capture does not hold this operation, so it takes no answer"),
            (true, _, true) => no("the capture recorded other values of this name: no answer"),
            (true, ..) => no("this operation holds this call, and the app made it once more"),
            _ => new(advice(call, stop.unread.as_ref())),
        };
        Some(Stop {
            kind,
            target: crate::commands::masked(target),
            command: answerable.then(|| format!("{command} --answer {call_key} <file>")),
            call_key,
            operation: named.map_or(operation.to_string(), shown),
            answer: crate::commands::masked(&answer),
        })
    }

    /// Writes what seeded replay found for the read where it stopped to
    /// `.reproit/answers/<capture>/sha256-<hex>.json`, and names the file and
    /// what it assumes (decision 293).
    pub fn write_found(&mut self, end: &ReplayEnd, root: &Path, id: &str) -> Result<(), CliError> {
        let stop = end.deciding().filter(|_| self.command.is_some());
        let Some((found, unread)) = stop.and_then(|s| s.found.as_ref().zip(s.unread.as_ref()))
        else {
            return Ok(());
        };
        let (noun, of) = match unread {
            Unread::Rows(table) => ("row", table.name.clone()),
            Unread::Documents(db, collection) => ("document", format!("{db}.{collection}")),
            Unread::Result(_) => return Ok(()),
        };
        let rows = &found["ok"][format!("{noun}s")];
        let count = rows.as_array().map_or(0, Vec::len);
        let (plural, verb) = [("s", "match"), ("", "matches")][usize::from(count == 1)];
        // Each part joined alone, so the printed path has one separator on Windows.
        let dir = root.join(".reproit").join("answers").join(id);
        // A call key is `sha256:<hex>`, and NTFS reads a colon in a name as a
        // hidden data stream of a file named `sha256`, so the name uses a dash.
        let file = dir.join(format!("{}.json", self.call_key.replace(':', "-")));
        std::fs::create_dir_all(&dir).map_err(|e| CliError::io(dir.display(), &e))?;
        crate::commands::init::write(&file, &found.to_string())?;
        let shown = quoted(&file.display().to_string());
        let command = self.command.take();
        self.command = command.map(|c| c.replace(" <file>", &format!(" {shown}")));
        self.answer = if count == 0 {
            // A read that found nothing gets a file that says so (decision 304).
            format!(
                "{shown}: this file says no {noun} of {of} matches. If production had one, add \
                 it here. \"example\" shows the columns of the read, and replay does not read it"
            )
        } else {
            format!(
                "{shown} holds {count} {noun}{plural} of {of}: the {noun}{plural} that the \
                 capture saw and that {verb} this read. Production may have had more"
            )
        };
        Ok(())
    }

    pub fn lines(&self) -> Vec<String> {
        let (kind, target, operation) = (self.kind, &self.target, &self.operation);
        let mut lines = vec![
            format!("unrecorded {kind} call in operation {operation}: {target}"),
            format!("call_key: {}", self.call_key),
        ];
        lines.extend(self.command.iter().map(|c| format!("answer it: {c}")));
        let open = self.command.as_ref().is_some_and(|c| c.ends_with("<file>"));
        let file = if open { "<file>: " } else { "" };
        lines.push(format!("{file}{}", self.answer));
        lines
    }
}

/// Whether the call takes an answer, and what the answer file holds or why it takes none.
fn advice(call: &Call, unread: Option<&Unread>) -> (bool, String) {
    let kind = call.kind();
    let no = |why: &str| (false, why.to_owned());
    match (kind, unread) {
        (EffectKind::Database, Some(Unread::Rows(_))) if !answerable_read(call) => {
            no("a write takes no answer: seeded replay runs it against the seeded rows")
        }
        (EffectKind::Database, Some(Unread::Documents(database, collection))) => {
            let seeded = "Seeded replay writes them to the collection before the run";
            let documents = format!("They are documents of {database}.{collection}. {seeded}");
            (true, format!("{}. {documents}", expected(call)))
        }
        (EffectKind::Database, Some(Unread::Rows(table))) => {
            let columns = table.columns.iter().filter(|c| !c.generated);
            let columns: Vec<&str> = columns.map(|c| c.name.as_str()).collect();
            let key = table.primary_key.as_deref().unwrap_or_default().join(", ");
            let (name, columns) = (&table.name, columns.join(", "));
            let rows = format!("Table {name} has columns {columns}, and primary key {key}");
            (true, format!("{}. {rows}", expected(call)))
        }
        (EffectKind::Database, Some(Unread::Result(live))) => (true, result_advice(live)),
        (EffectKind::Database, None) => {
            no("a database call takes rows only where seeded replay stops at a read")
        }
        _ => (ANSWERED_KINDS.contains(&kind), expected(call)),
    }
}

/// What the answer file of a read with a computed column holds (decision 314).
fn result_advice(live: &Value) -> String {
    let column = |(name, class): (String, Option<&str>)| {
        format!("{}: <{}>", Value::String(name), class.unwrap_or("value"))
    };
    let columns: Vec<String> = result_columns(live).into_iter().map(column).collect();
    format!(
        "the answer is the result of this read in production: {{\"ok\": {{\"rows\": [{{{}}}]}}}}, \
         each row with each column of the result. Seeded replay gives these rows to the app as \
         the result, because the capture cannot prove a computed column",
        columns.join(", ")
    )
}

/// The command that a printed next step repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// `reproit <id>`, which only replays.
    Replay,
    /// `reproit keep <id>`, which saves the answered check.
    Keep,
}

/// The start of the `verb` command for a check of `id`.
pub fn command(verb: Verb, id: &str, sandboxed: bool) -> String {
    let verb = if verb == Verb::Keep { "keep " } else { "" };
    let sandbox = if sandboxed { "" } else { " --no-sandbox" };
    format!("reproit {verb}{}{sandbox}", quoted(id))
}

/// The command as given, with its `flags` and `--answer` pairs, so the
/// printed one adds only the next answer.
pub fn repeated<'a>(
    verb: Verb,
    id: &str,
    replay: &ReplayFlags,
    flags: impl Iterator<Item = (&'a str, &'a String)>,
    answers: &[String],
) -> String {
    let mut parts = vec![command(verb, id, !replay.no_sandbox)];
    parts.extend(flags.flat_map(|(flag, value)| [flag.to_owned(), quoted(value)]));
    for pair in answers.chunks(2) {
        parts.push("--answer".into());
        parts.extend(pair.iter().map(|part| quoted(part)));
    }
    parts.extend(replay.no_build.then(|| "--no-build".to_owned()));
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

/// One `--answer <call_key> <file>`.
pub struct Answer {
    pub call_key: String,
    pub file: PathBuf,
    result: Value,
    used: bool,
}

/// Reads each `--answer` pair. A call key that is not valid, given twice,
/// or an env read that the capture recorded is refused before any replay.
pub fn read(pairs: &[String], capture: &Capture) -> Result<Vec<Answer>, CliError> {
    let mut answers: Vec<Answer> = Vec::new();
    for pair in pairs.chunks(2) {
        let [call_key, file] = pair else {
            return Err(CliError::Usage("--answer needs <call_key> <file>".into()));
        };
        let usage = |reason: String| CliError::Usage(format!("--answer {call_key}: {reason}"));
        let hex = call_key.strip_prefix("sha256:").unwrap_or_default();
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            let digits = "a call key is sha256: and 64 lowercase hex digits";
            return Err(usage(digits.into()));
        }
        if answers.iter().any(|answer| &answer.call_key == call_key) {
            return Err(usage("the call key is given twice".into()));
        }
        refuse_recorded(capture, None, call_key)?;
        let result = read_json(Path::new(file)).map_err(usage)?;
        answers.push(Answer {
            call_key: call_key.clone(),
            file: file.into(),
            result,
            used: false,
        });
    }
    Ok(answers)
}

/// At most one frame, because the replay server sends the result in one.
fn read_json(file: &Path) -> Result<Value, String> {
    let shown = file.display();
    let opened = std::fs::File::open(file).map_err(|e| format!("{shown}: {e}"))?;
    let mut bytes = Vec::new();
    let read = opened.take(FRAME_BYTES as u64 + 1).read_to_end(&mut bytes);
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
    let mut unused = answers.iter_mut();
    let Some(answer) = unused.find(|a| a.call_key == call_key && !a.used) else {
        return Ok(false);
    };
    let file = answer.file.display();
    let refused = |reason: String| CliError::Usage(format!("--answer {call_key} {file}: {reason}"));
    check(&stop.call, &answer.result).map_err(refused)?;
    refuse_recorded(capture, Some(&stop.operation), &call_key)?;
    // Rows and documents become seed state, checked against the table or
    // collection where seeded replay stopped. Strict replay never serves them
    // (see `Matcher::new`).
    let (call, given) = (&stop.call, &answer.result);
    let result = match &stop.unread {
        _ if !matches!(call, Call::Database { .. }) => given.clone(),
        Some(Unread::Rows(table)) => answer_rows(table, call, given).map_err(refused)?,
        Some(Unread::Documents(db, collection)) => {
            let ns = (db.clone(), collection.clone());
            answer_documents(capture, &ns, given).map_err(refused)?
        }
        Some(Unread::Result(live)) => answer_result(live, call, given).map_err(refused)?,
        None => return Err(refused(advice(call, None).1)),
    };
    let operation = capture.operations_mut().find(|op| op.id == stop.operation);
    let missing = || refused(format!("the capture has no operation {}", stop.operation));
    let operation = operation.ok_or_else(missing)?;
    let seq = u32::try_from(operation.effects.len()).map_err(|e| refused(e.to_string()))?;
    let effect = Effect::new(seq, stop.call.clone(), result);
    operation.effects.push(effect.into_answer());
    answer.used = true;
    Ok(true)
}

/// An answer that replay never asked for proves nothing, so it is refused.
/// The error names what the deciding replay gave, so a run that crashed or
/// timed out is not taken for a stop at another call (decision 271).
pub fn refuse_unused(answers: &[Answer], (end, comparison, _): &Decided) -> Result<(), CliError> {
    let Some(answer) = answers.iter().find(|answer| !answer.used) else {
        return Ok(());
    };
    let stops = matches!(comparison.verdict, Verdict::Diverged | Verdict::Incomplete);
    let stop = end.as_ref().and_then(ReplayEnd::deciding).filter(|_| stops);
    let at = stop.map(|s| format!(" at {} (call_key {})", s.call.summary(), s.call.key()));
    let (verdict, detail) = (comparison.verdict, &comparison.detail);
    let gave = format!("{verdict}{}: {detail}", at.unwrap_or_default());
    Err(CliError::Usage(format!(
        "--answer {}: replay did not stop at this call. It gave {}\nAn answer fills in only \
         the call where replay stopped",
        answer.call_key,
        crate::commands::masked(&gave)
    )))
}

/// An answer never replaces or shadows a recorded call.
fn refuse_recorded(capture: &Capture, at: Option<&OperationId>, key: &str) -> Result<(), CliError> {
    recorded_in(capture, at, key).map_or(Ok(()), |operation| {
        Err(CliError::Usage(format!(
            "--answer {key}: operation {operation} already has a recording of this call. An \
             answer never replaces a recorded call"
        )))
    })
}

/// The operation whose recording an answer in `at` would replace: `at`, or for
/// an env read any operation (decision 251). With no `at`, only env reads count.
pub fn recorded_in(capture: &Capture, at: Option<&OperationId>, key: &str) -> Option<String> {
    let env = |e: &Effect| e.kind() == EffectKind::Env;
    let shadows = |o: &Operation, e: &Effect| e.call_key == key && (at == Some(&o.id) || env(e));
    let holds = |o: &&Operation| o.effects.iter().any(|e| shadows(o, e));
    capture.operations().find(holds).map(|op| op.id.to_string())
}

/// The answered calls of a capture, for example `POST payments.test/charge`.
pub fn answered(capture: &Capture) -> Vec<String> {
    let effects = capture.operations().flat_map(|op| &op.effects);
    let masked = |e: &Effect| crate::commands::masked(&label(&e.call));
    effects.filter(|e| e.is_answer()).map(masked).collect()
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

/// A verdict with how it was proven, never bare: `fixed (recorded)`,
/// `fixed (seeded)`, `fixed (1 answered call: POST payments.test/charge)`,
/// or `fixed (seeded, 2 answered calls: ...)`. A pinned failure comes first:
/// `fixed (expected failure: status 503, recorded)`.
pub fn verdict_text(verdict: Verdict, seeded: bool, calls: &[String], pin: Option<&str>) -> String {
    let mut notes: Vec<String> = pin.iter().map(|p| format!("expected {p}")).collect();
    let pinned = notes.len();
    notes.extend(seeded.then(|| "seeded".to_owned()));
    if !calls.is_empty() {
        let (count, plural) = (calls.len(), if calls.len() == 1 { "" } else { "s" });
        let calls = calls.join(", ");
        notes.push(format!("{count} answered call{plural}: {calls}"));
    }
    if notes.len() == pinned {
        notes.push("recorded".to_owned());
    }
    format!("{verdict} ({})", notes.join(", "))
}

#[cfg(test)]
mod tests {
    use reproit_engine::compare::Comparison;
    use reproit_engine::serve::Divergence;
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
        let capture = serde_json::from_value(json!({"format": 2, "id": "f-1", "label": "failure",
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
            unread: None,
            found: None,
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
            (added.seq, added.is_answer(), &added.call_key),
            (1, true, &key)
        );
        assert!(reproit_record::encode_capture(&capture).is_ok());
        assert_eq!(answered(&capture), ["POST payments.test/charge"]);
        // Used once: the same call again is not filled.
        assert!(!fill(&mut capture, &stop, &mut read).unwrap());
        let divergence = Divergence::at("new call".into(), &stop.operation, &stop.call, None);
        let end = Some(ReplayEnd::Diverged(divergence));
        let decided = (end, Comparison::new(Verdict::Diverged, "new call"), false);
        let unused = refuse_unused(&read, &decided).unwrap_err().to_string();
        assert!(
            unused.contains(&other) && unused.contains("did not stop"),
            "{unused}"
        );
        // The error names the call where replay stopped instead.
        let at = format!(
            "It gave diverged at {} (call_key {key})",
            stop.call.summary()
        );
        assert!(unused.contains(&at), "{unused}");
    }

    /// A run that ended without a stop, as a crash under load, is named as
    /// such, never only as a stop at another call (decision 271).
    #[test]
    fn an_unused_answer_names_what_replay_gave() {
        let dir = tempfile::tempdir().unwrap();
        let (capture, stop) = capture();
        let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
        let read = read(&answers(dir.path(), &[(&stop.call.key(), paid)]), &capture).unwrap();
        let crashed = "the app did not finish startup within 60s";
        let end = Some(ReplayEnd::Crashed(crashed.into()));
        let decided = (end, Comparison::new(Verdict::Diverged, crashed), true);
        let unused = refuse_unused(&read, &decided).unwrap_err().to_string();
        let gave = format!("did not stop at this call. It gave diverged: {crashed}");
        assert!(
            unused.contains(&gave) && !unused.contains("call_key"),
            "{unused}"
        );
        let fixed = (None, Comparison::new(Verdict::Fixed, "status 200"), false);
        assert!(
            refuse_unused(&read, &fixed)
                .unwrap_err()
                .to_string()
                .contains("fixed: status")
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
        let port = command(Verb::Keep, "f-1", true);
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
        assert!(
            shown.answer.contains("made it once more"),
            "{}",
            shown.answer
        );
    }

    /// Trial 26: the prefix holds the call, and the target never made it.
    /// The call is new in the target and takes an answer. A call that the
    /// target recorded and an env read that any operation recorded do not.
    #[test]
    fn a_call_that_only_another_operation_recorded_takes_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (mut capture, stop) = capture();
        let key = stop.call.key();
        let mut earlier = capture.target.clone();
        earlier.id = OperationId::try_from("h0".to_owned()).unwrap();
        let paid = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
        earlier
            .effects
            .push(Effect::new(1, stop.call.clone(), paid.clone()));
        capture.prefix.push(earlier);
        let end = ReplayEnd::Diverged(reproit_engine::serve::Divergence {
            reason: "http".into(),
            unrecorded: Some(stop.clone()),
        });
        let port = command(Verb::Keep, "f-1", true);
        let shown = Stop::of(Some(&end), Verdict::Diverged, &capture, &port).unwrap();
        assert!(shown.command.is_some());
        assert!(
            shown
                .answer
                .starts_with("the call is new in this operation. an http answer")
        );
        assert!(!shown.answer.contains("once more"), "{}", shown.answer);

        let flags = answers(dir.path(), &[(&key, paid)]);
        let mut first = read(&flags, &capture).unwrap();
        assert!(fill(&mut capture, &stop, &mut first).unwrap());
        assert!(capture.target.effects.last().unwrap().is_answer());
        // The target now holds the call: a second answer would replace it.
        let mut again = read(&flags, &capture).unwrap();
        let refused = fill(&mut capture, &stop, &mut again)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("operation h1 already has a recording"),
            "{refused}"
        );

        // The environment belongs to the process (decision 251).
        let env = capture.target.effects[0].clone();
        capture.target.effects.clear();
        let ok = json!({"ok": {"value": "x"}});
        let flags = answers(dir.path(), &[(&env.call_key, ok)]);
        let refused = read(&flags, &capture).err().unwrap().to_string();
        assert!(
            refused.contains("operation h0 already has a recording"),
            "{refused}"
        );
        let stop = Unrecorded {
            call: env.call,
            ..stop
        };
        let end = ReplayEnd::Diverged(reproit_engine::serve::Divergence {
            reason: "env".into(),
            unrecorded: Some(stop),
        });
        let shown = Stop::of(Some(&end), Verdict::Diverged, &capture, &port).unwrap();
        assert!(shown.command.is_none());
        assert!(
            shown.answer.contains("other values of this name"),
            "{}",
            shown.answer
        );
    }

    /// Trial 42 (decision 314): a fixed count over rows that the capture read
    /// in part takes its result rows, checked against the live columns.
    #[test]
    fn a_computed_read_prints_its_answer_and_takes_result_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut capture, stop) = capture();
        let sql = "SELECT count(*)::int AS customer_count FROM customers WHERE id=$1";
        let call = Call::Database {
            system: reproit_record::System::Postgres,
            sql: sql.into(),
            params: vec![json!("1")],
        };
        let live = json!({"command": "SELECT", "rowCount": 1, "rows": [{"customer_count": 0}],
            "fields": [{"name": "customer_count", "dataTypeID": 23}],
            "origins": [{"name": "customer_count", "table": null, "column": null}]});
        let stop = Unrecorded {
            call,
            unread: Some(Unread::Result(live)),
            ..stop
        };
        let key = stop.call.key();
        let end = ReplayEnd::Diverged(Divergence {
            reason: "computed".into(),
            unrecorded: Some(stop.clone()),
        });
        let replay = command(Verb::Replay, "f-1", true);
        let shown = Stop::of(Some(&end), Verdict::Incomplete, &capture, &replay).unwrap();
        let printed = format!("reproit f-1 --answer {key} <file>");
        assert_eq!(shown.command.as_deref(), Some(printed.as_str()));
        let rows = r#"{"ok": {"rows": [{"customer_count": <number>}]}}"#;
        assert!(shown.answer.contains(rows), "{}", shown.answer);
        let bad = json!({"ok": {"rows": [{"customer_count": "1"}]}});
        let mut read_bad = read(&answers(dir.path(), &[(&key, bad)]), &capture).unwrap();
        let refused = fill(&mut capture, &stop, &mut read_bad)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("holds a number"), "{refused}");
        let good = json!({"ok": {"rows": [{"customer_count": 1}]}});
        let mut read_good = read(&answers(dir.path(), &[(&key, good)]), &capture).unwrap();
        assert!(fill(&mut capture, &stop, &mut read_good).unwrap());
        let added = capture.target.effects.last().unwrap();
        assert!(added.is_answer() && reproit_engine::seed::serves(added));
        assert_eq!(added.result()["ok"]["rows"], json!([{"customer_count": 1}]));
        let calls = answered(&capture);
        let text = verdict_text(Verdict::Fixed, true, &calls, None);
        assert!(
            text.starts_with("fixed (seeded, 1 answered call: "),
            "{text}"
        );
    }

    #[test]
    fn every_verdict_says_how_it_was_proven() {
        let recorded = verdict_text(Verdict::StillFails, false, &[], None);
        assert_eq!(recorded, "still_fails (recorded)");
        assert_eq!(
            verdict_text(Verdict::Fixed, true, &[], None),
            "fixed (seeded)"
        );
        let pinned = verdict_text(Verdict::Fixed, false, &[], Some("failure: status 503"));
        assert_eq!(pinned, "fixed (expected failure: status 503, recorded)");
        let pinned = verdict_text(Verdict::Fixed, true, &[], Some("failure: status 503"));
        assert_eq!(pinned, "fixed (expected failure: status 503, seeded)");
        let status = verdict_text(Verdict::StillFails, false, &[], Some("status 200"));
        assert_eq!(status, "still_fails (expected status 200, recorded)");
        let one = ["POST payments/charge".to_owned()];
        let text = verdict_text(Verdict::Fixed, false, &one, None);
        assert_eq!(text, "fixed (1 answered call: POST payments/charge)");
        let two = [one[0].clone(), "env PAYMENTS_URL".to_owned()];
        assert_eq!(
            verdict_text(Verdict::Fixed, true, &two, None),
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
