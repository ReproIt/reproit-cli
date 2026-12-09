//! Crash captures of a process whose journal key is gone (decision 176). The
//! next start finds the unfinished operations from the clear frames and
//! uploads, for each one, a sealed crash object: the still sealed records of
//! the startup, the operation, and the operations before it, with the record
//! key sealed to `[sink] public_key`. The CLI opens it with
//! `REPROIT_PRIVATE_KEY` (`open`).

use std::collections::{BTreeSet, HashMap, VecDeque};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reproit_record::limits::{
    CAPTURE_BYTES, PREFIX_BYTES, PREFIX_OPERATIONS, SUBJECTS_PER_CAPTURE, UPLOAD_CAPTURES,
};
use reproit_record::{Capture, CaptureId, CrashSource, Label, Revision};
use serde::{Deserialize, Serialize};

use super::frame::{self, Kind};
use super::seal::RecordKey;
use super::{
    CLEAN, LOSSY_AT, Meta, Record, Recovered, STATE_AT, areas, crash_captures_with, get_u32,
    meta_of, wrapped_of,
};
use crate::buffer::{Recorder, mark_oversized, now_ms, rules_redactor_with};
use crate::sink::seal::Opener as PrivateKey;

const VERSION: u32 = 1;
/// A capture starts another way.
const START: &[u8] = br#"{"sealed_crash":"#;
/// Room in `CAPTURE_BYTES` for the fields around the records.
const OBJECT_SLACK_BYTES: usize = 64 * 1024;
/// The JSON of a record adds its quotes and a comma to its base64.
const RECORD_JSON_BYTES: usize = 3;

#[derive(Serialize, Deserialize)]
struct Object {
    sealed_crash: u32,
    id: CaptureId,
    captured_at_ms: u64,
    meta: Meta,
    lossy: bool,
    /// When the process last ran (`ALIVE_AT`). Objects before decision 240 have none.
    #[serde(default)]
    alive_ms: u64,
    /// The frame token of the target operation.
    target: String,
    /// Base64 of the record key sealed to `[sink] public_key`.
    record_key: String,
    /// Base64 of the sealed records with their frames, in write order.
    records: Vec<String>,
    subjects: Vec<String>,
}

/// The records of one operation, each with its place in the journal.
#[derive(Default)]
struct Op<'a> {
    token: &'a [u8],
    records: Vec<(usize, &'a [u8])>,
    bytes: usize,
    fatal: bool,
    /// Reported for memory pressure, so not a crash.
    pressure: bool,
}

impl<'a> Op<'a> {
    fn push(&mut self, index: usize, record: &'a [u8]) {
        self.bytes += record.len().div_ceil(3) * 4 + RECORD_JSON_BYTES;
        self.records.push((index, record));
    }
}

/// The operations of a journal, from its frames only.
#[derive(Default)]
struct Walk<'a> {
    startup: Option<Op<'a>>,
    open: HashMap<&'a [u8], Op<'a>>,
    order: Vec<&'a [u8]>,
    /// Within the prefix limits, as `buffer::Ring` keeps them.
    finished: VecDeque<Op<'a>>,
    finished_bytes: usize,
}

impl<'a> Walk<'a> {
    /// Follows the records as `Recovered::apply` does.
    fn of(bytes: &'a [u8]) -> Walk<'a> {
        let mut walk = Walk::default();
        for (index, record) in areas(bytes).flatten().enumerate() {
            let Some((frame, _)) = frame::split(record) else {
                continue;
            };
            let token = frame.token;
            match frame.kind {
                Kind::Begin => {
                    let mut op = Op {
                        token,
                        ..Op::default()
                    };
                    op.push(index, record);
                    if walk.open.insert(token, op).is_none() {
                        walk.order.push(token);
                    }
                }
                Kind::Input | Kind::Effect | Kind::Incomplete | Kind::Fatal => {
                    if let Some(op) = walk.open.get_mut(token) {
                        op.push(index, record);
                        op.fatal |= frame.kind == Kind::Fatal;
                    } else if frame.kind == Kind::Effect {
                        walk.push_late(token, index, record);
                    }
                }
                Kind::Pressure => walk.open.get_mut(token).map_or((), |op| op.pressure = true),
                Kind::End => {
                    if let Some(mut op) = walk.open.remove(token) {
                        op.push(index, record);
                        walk.end(token, op);
                    }
                }
                Kind::Other => {}
            }
        }
        walk
    }

    /// An effect after the end record, as `Recovered::apply` keeps it.
    fn push_late(&mut self, token: &[u8], index: usize, record: &'a [u8]) {
        if token == b"startup" {
            if let Some(op) = &mut self.startup {
                op.push(index, record);
            }
        } else if let Some(op) = self.finished.iter_mut().rev().find(|op| op.token == token) {
            let before = op.bytes;
            op.push(index, record);
            self.finished_bytes += op.bytes - before;
        }
    }

    fn end(&mut self, token: &[u8], op: Op<'a>) {
        if token == b"startup" {
            self.startup = Some(op);
            return;
        }
        self.finished_bytes += op.bytes;
        self.finished.push_back(op);
        while (self.finished.len() > PREFIX_OPERATIONS || self.finished_bytes > PREFIX_BYTES)
            && let Some(old) = self.finished.pop_front()
        {
            self.finished_bytes -= old.bytes;
        }
    }
}

#[cfg(test)]
pub(crate) use self::tests::objects;

/// What an ended journal that no key here opens holds.
#[derive(Default)]
pub(crate) struct Found {
    pub objects: Vec<(String, Vec<u8>)>,
    /// Operations in flight at the end that the process already reported for
    /// memory pressure (decision 315).
    pub reported: usize,
}

/// `objects`, and the count of operations with a pressure mark.
pub(crate) fn found(bytes: &[u8], recorder: &Recorder) -> Option<Found> {
    let meta = meta_of(bytes).ok()?;
    let wrapped = wrapped_of(bytes)?;
    if get_u32(bytes, STATE_AT) == CLEAN {
        return Some(Found::default());
    }
    let walk = Walk::of(bytes);
    let Some(startup) = &walk.startup else {
        return Some(Found::default());
    };
    // As `crash_captures_with`: no task, and only the operations that a
    // fatal error names when there is one.
    let (reported, mut targets): (Vec<_>, Vec<_>) = (walk.order.iter())
        .filter(|token| !frame::is_task(token))
        .filter_map(|token| Some((*token, walk.open.get(token)?)))
        .partition(|(_, op)| op.pressure);
    let any_fatal = targets.iter().any(|(_, op)| op.fatal);
    targets.retain(|(_, op)| !any_fatal || op.fatal);
    let lossy = get_u32(bytes, LOSSY_AT) != 0;
    let object = |(token, target): (&[u8], &Op<'_>)| {
        let records = select(startup, target, &walk.finished)?;
        let object = Object {
            sealed_crash: VERSION,
            id: recorder.capture_id(Label::Failure)?,
            captured_at_ms: now_ms(),
            meta: meta.clone(),
            lossy,
            alive_ms: super::alive_ms(bytes),
            target: String::from_utf8_lossy(token).into_owned(),
            record_key: STANDARD.encode(wrapped),
            records: records.iter().map(|r| STANDARD.encode(r)).collect(),
            subjects: subjects(&records),
        };
        let json = serde_json::to_vec(&object).ok()?;
        (json.len() <= CAPTURE_BYTES).then(|| (format!("captures/{}.json", object.id), json))
    };
    let objects = targets.into_iter().take(UPLOAD_CAPTURES).filter_map(object);
    Some(Found {
        objects: objects.collect(),
        reported: reported.len(),
    })
}

/// The records of the startup, the target, and the newest ended operations
/// that fit in one capture, in write order. `None` when the startup and the
/// target alone do not fit.
fn select<'a>(startup: &Op<'a>, target: &Op<'a>, done: &VecDeque<Op<'a>>) -> Option<Vec<&'a [u8]>> {
    let budget = CAPTURE_BYTES - OBJECT_SLACK_BYTES;
    let mut used = startup.bytes + target.bytes;
    (used <= budget).then_some(())?;
    let mut chosen = vec![startup, target];
    for op in done.iter().rev() {
        if used + op.bytes > budget {
            break;
        }
        used += op.bytes;
        chosen.push(op);
    }
    let mut records: Vec<_> = chosen.iter().flat_map(|op| &op.records).collect();
    records.sort_unstable_by_key(|(index, _)| *index);
    Some(records.into_iter().map(|&(_, record)| record).collect())
}

/// The subject masks in the frames of `records`, sorted, as a capture holds
/// them.
fn subjects(records: &[&[u8]]) -> Vec<String> {
    let frames = records.iter().filter_map(|record| frame::split(record));
    let all = frames.flat_map(|(frame, _)| frame.subjects().map(hex::encode).collect::<Vec<_>>());
    let all: BTreeSet<String> = all.collect();
    all.into_iter().take(SUBJECTS_PER_CAPTURE).collect()
}

/// The crash capture in `plain`, a sink object that `REPROIT_PRIVATE_KEY`
/// opened, or `None` when it is not a sealed crash object. It is made as a
/// next start makes it, for a process that ended in a way no one saw.
pub fn open(plain: &[u8], private: &PrivateKey) -> Result<Option<Capture>, String> {
    if !plain.starts_with(START) {
        return Ok(None);
    }
    let object: Object = serde_json::from_slice(plain)
        .map_err(|error| format!("the sealed crash object is not valid: {error}"))?;
    if object.sealed_crash != VERSION {
        return Err(format!(
            "the sealed crash object has format {}, and this CLI reads format {VERSION}: \
             update the CLI",
            object.sealed_crash
        ));
    }
    let base64 = |text: &str| {
        (STANDARD.decode(text)).map_err(|_| "the sealed crash object is damaged".to_owned())
    };
    let key = RecordKey::unwrap(&base64(&object.record_key)?, private)?;
    let mut recovered = Recovered {
        meta: object.meta.clone(),
        lossy: object.lossy,
        alive_ms: object.alive_ms,
        ..Recovered::default()
    };
    let mut target = None;
    for text in &object.records {
        let record = base64(text)?;
        // A damaged record is left out, as the reader of a journal does.
        let json = key.open(&record);
        let Some(parsed) = json.and_then(|j| serde_json::from_slice::<Record>(&j).ok()) else {
            continue;
        };
        if let (Some((frame, _)), Record::Begin { id, .. }) = (frame::split(&record), &parsed)
            && frame.token == object.target.as_bytes()
        {
            target = Some(id.clone());
        }
        recovered.apply(parsed);
    }
    recovered.finish();
    let missing = "the sealed crash object holds no crash: its startup or its operation is \
                   damaged";
    let target = target.ok_or(missing)?;
    // A revision that is not valid is an error of the object, not a missing crash.
    Revision::try_from(object.meta.revision.clone())?;
    let how = (CrashSource::Crashed, None, None);
    let id = |_| Some(object.id.clone());
    let mut captures = crash_captures_with(recovered, how, &id, &mut |_| true);
    let at = (captures.iter().position(|c| c.target.id == target)).ok_or(missing)?;
    // As at a next start, it redacts again, which also fills the body digests.
    // Masking a mask changes nothing. The key comes from the object, so each
    // read gives the same capture.
    let mut capture = rules_redactor_with(key.mask_key()).redact(captures.swap_remove(at));
    capture.captured_at_ms = object.captured_at_ms;
    capture.subjects = object.subjects;
    mark_oversized(&mut capture);
    Ok(Some(capture))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use reproit_record::{Input, OperationId, decode_capture};
    use serde_json::json;

    use super::*;
    use crate::buffer::RecordSettings;
    use crate::journal::seal::JournalKey;
    use crate::journal::{CrashReporter, Journal};
    use crate::sink::{SPOOL_RETRY, Store, Uploader, subject_key};

    /// The sealed crash objects of an ended journal that no key here opens, with
    /// their store keys. `None` when the journal holds no sealed record key
    /// (`[sink] public_key` was not set): then nothing can open it.
    pub(crate) fn objects(bytes: &[u8], recorder: &Recorder) -> Option<Vec<(String, Vec<u8>)>> {
        found(bytes, recorder).map(|found| found.objects)
    }
    use crate::test_support::{http_input, keys};

    const SUBJECT: [u8; 16] = [0xab; 16];

    fn query() -> reproit_record::Call {
        reproit_record::Call::Database {
            system: reproit_record::System::Postgres,
            sql: "SELECT pg_sleep(9)".into(),
            params: vec![],
        }
    }

    fn recorder(dir: &Path) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("1234567".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let sink = Store::Local(dir.join("sink"));
        let seal = Some(keys().0.clone());
        let uploader = Uploader::start(sink, dir.join("spool"), SPOOL_RETRY, false, seal);
        let redactor = crate::redact::Redactor::new(reproit_record::config::Redact::default());
        Recorder::new(settings, redactor, uploader)
    }

    fn begin(journal: &Journal, id: &str, subjects: &[[u8; 16]]) {
        let input = if id == "startup" {
            Input::Startup {}
        } else {
            http_input("POST", "/gift", json!({"note": "Carol"}))
        };
        let record = Record::Begin {
            id: OperationId::try_from(id.to_owned()).unwrap(),
            name: format!("POST /gift {id}"),
            parent: None,
            input: serde_json::to_value(input).unwrap(),
            at_us: None,
            unsampled: false,
        };
        journal.write_record(&serde_json::to_vec(&record).unwrap(), subjects);
    }

    fn end(journal: &Journal, id: &str) {
        let json = format!(r#"{{"t":"end","id":"{id}","status":200,"error":null}}"#);
        journal.write_json(json.as_bytes());
    }

    /// The process wrote its journal with a key that is gone.
    fn crashed_journal(dir: &Path) -> Vec<u8> {
        let meta = Meta {
            revision: "abcdef0".into(),
            runtime: "node".into(),
            pid: 3,
            ..Meta::default()
        };
        let key = JournalKey::random().unwrap();
        let journal = Journal::create(dir, &meta, 16 << 20, &key, Some(&keys().0)).unwrap();
        begin(&journal, "startup", &[]);
        end(&journal, "startup");
        journal.end_startup();
        begin(&journal, "h1", &[]);
        end(&journal, "h1");
        // A log line after the response reads the clock (trial 21).
        let clock = r#""call":{"kind":"clock","call":{"source":"wall"}},"result":{"ok":5}}"#;
        for id in ["h1", "startup"] {
            let late = format!(r#"{{"t":"effect","id":"{id}",{clock}"#);
            journal.write_json(late.as_bytes());
        }
        begin(&journal, "h2", &[SUBJECT]);
        // The query that h2 waited on at the crash (decision 240).
        let pending = Record::Pending {
            id: OperationId::try_from("h2".to_owned()).unwrap(),
            call: query(),
            at_ms: crate::buffer::now_ms() - 1_500,
        };
        journal.write_record(&serde_json::to_vec(&pending).unwrap(), &[]);
        journal.touch();
        begin(&journal, "h2/t0", &[]);
        begin(&journal, "order-555-0100", &[]);
        journal.view().unwrap().to_vec()
    }

    fn sink_objects(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let captures = dir.join("sink/captures");
        let mut objects: Vec<_> = std::fs::read_dir(captures)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read(path).unwrap())
            })
            .collect();
        objects.sort();
        objects
    }

    /// Trial 9 follow-up: a crash, or a kill of the whole container, still
    /// gives a capture at the next start, as before decision
    /// 176. The next start uploads the records still sealed, and the CLI
    /// makes the capture with the project private key.
    #[test]
    fn a_journal_whose_key_is_gone_gives_sealed_crashes_that_the_private_key_opens() {
        let dir = tempfile::tempdir().unwrap();
        crashed_journal(&dir.path().join("journal"));
        let journals = dir.path().join("journal");
        let key = Some(JournalKey::random().unwrap());
        let reporter = CrashReporter::new(journals.clone(), recorder(dir.path()), key.clone());
        // h2 and the job are unfinished (a task is replayed inside its
        // parent). Their routes are sealed, so they are one group, and the
        // crash limit takes the first.
        let queued = reporter.report_ended().queued;
        assert_eq!(queued, 1);
        let left = || std::fs::read_dir(&journals).unwrap().count();
        assert_eq!(left(), 1, "only the crash limit file is left");
        reporter.recorder.uploader().drain(Duration::from_secs(5));
        // The next process of a crash loop, in the same interval.
        crashed_journal(&journals);
        let next = CrashReporter::new(journals.clone(), recorder(dir.path()), key);
        assert_eq!(next.report_ended().queued, 0);
        assert_eq!(left(), 1, "a refused journal is deleted too");
        next.recorder.uploader().drain(Duration::from_secs(5));
        let objects = sink_objects(dir.path());
        assert_eq!(objects.len(), 1);
        let private = &keys().1;
        let mut targets = Vec::new();
        for (id, sealed) in objects {
            let plain = private.open(&sealed).unwrap();
            assert!(plain.starts_with(START));
            // Each marker is 5 bytes or more, so random sealed bytes do not hold
            // one by chance. A bare "555" did (decision 178 follow-up).
            for hidden in ["Carol", "POST /gift", "order-555-0100", "555-0100"] {
                let found = memchr::memmem::find(&plain, hidden.as_bytes());
                assert!(found.is_none(), "{hidden} is sealed");
            }
            let capture = open(&plain, private).unwrap().unwrap();
            // Each read masks with the key of the object, so it gives the
            // same capture and a proof of its replay holds (decision 328).
            let again = reproit_record::encode_capture(&open(&plain, private).unwrap().unwrap());
            let first = reproit_record::encode_capture(&capture).unwrap();
            assert_eq!(again.unwrap(), first);
            assert!(String::from_utf8_lossy(&first).contains("redacted-"));
            assert_eq!(capture.id.as_str(), id);
            assert_eq!(capture.revision.as_str(), "abcdef0");
            assert_eq!(capture.runtime, "node");
            let kind = &capture.crash.as_ref().unwrap().kind;
            assert_eq!(*kind, reproit_record::CrashKind::Unknown);
            let error = capture.target.outcome.error.as_ref().unwrap();
            assert_eq!(error.error_type, "crashed:unknown");
            assert_eq!(capture.startup.id.as_str(), "startup");
            assert_eq!(capture.prefix.len(), 1, "h1 ended before the crash");
            // The effects after the end records (decision 255).
            assert_eq!(capture.prefix[0].effects.len(), 1);
            assert_eq!(capture.startup.effects.len(), 1);
            let encoded = reproit_record::encode_capture(&capture).unwrap();
            assert_eq!(decode_capture(&encoded).unwrap().id, capture.id);
            let target = capture.target.id.as_str().to_owned();
            if target == "h2" {
                let pending = capture.target.effects.last().unwrap();
                assert_eq!(pending.call, query());
                let waited = pending.waited_ms().unwrap();
                assert!((1_500..2_500).contains(&waited), "{waited}");
                let subject = hex::encode(SUBJECT);
                assert_eq!(capture.subjects, std::slice::from_ref(&subject));
                let index = dir.path().join("sink").join(subject_key(&subject, &id));
                assert!(index.is_file(), "the subject index names the sealed crash");
            } else {
                assert_eq!(capture.subjects, Vec::<String>::new());
            }
            targets.push(target);
        }
        assert_eq!(targets, ["h2"]);
    }

    #[test]
    fn only_the_project_private_key_opens_a_sealed_crash_and_a_capture_passes_through() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = crashed_journal(dir.path());
        let objects = objects(&bytes, &recorder(dir.path())).unwrap();
        let other = PrivateKey::parse(Some(&crate::sink::seal::generate().1)).unwrap();
        let error = open(&objects[0].1, &other).err().unwrap();
        assert!(error.contains("REPROIT_PRIVATE_KEY"), "{error}");
        assert!(open(br#"{"id":"f-1"}"#, &other).unwrap().is_none());
        let mut newer = objects[0].1.clone();
        newer[START.len()] = b'9';
        let error = open(&newer, &keys().1).err().unwrap();
        assert!(error.contains("update the CLI"), "{error}");
    }

    /// Trial 31: a Node.js request body above the capture limit is journaled
    /// raw, and the reader stores only its digest. The capture that the CLI
    /// makes from the sealed crash object was `complete`, so validation
    /// refused it and every command stopped. It is `incomplete`, with the
    /// reason (decision 302).
    #[test]
    fn a_sealed_crash_with_a_body_above_the_limit_is_incomplete_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let meta = Meta {
            revision: "abcdef0".into(),
            runtime: "node".into(),
            pid: 3,
            ..Meta::default()
        };
        let key = JournalKey::random().unwrap();
        let journal = Journal::create(dir.path(), &meta, 16 << 20, &key, Some(&keys().0)).unwrap();
        begin(&journal, "startup", &[]);
        end(&journal, "startup");
        journal.end_startup();
        let size = reproit_record::limits::BODY_BYTES + 1;
        let raw = STANDARD.encode(vec![b'a'; size]);
        let input = json!({"kind": "http", "input": {"method": "POST", "path": "/customers",
            "headers": [], "body": {"raw": raw, "content_type": "application/json"}}});
        let record = json!({"t": "begin", "id": "big", "name": "POST /customers", "parent": null,
            "input": input});
        journal.write_json(&serde_json::to_vec(&record).unwrap());
        let bytes = journal.view().unwrap().to_vec();
        let objects = objects(&bytes, &recorder(dir.path())).unwrap();
        let capture = open(&objects[0].1, &keys().1).unwrap().unwrap();
        let limit = reproit_record::limits::BODY_BYTES;
        let reason =
            format!("the request body of {size} bytes is over the capture limit of {limit} bytes");
        let incomplete = reproit_record::Replayability::Incomplete {
            reason,
            cut: vec![],
        };
        assert_eq!(capture.replayability, incomplete);
        let encoded = reproit_record::encode_capture(&capture).unwrap();
        assert_eq!(decode_capture(&encoded).unwrap().id, capture.id);
    }

    /// A journal that ended cleanly holds no crash to report.
    #[test]
    fn a_clean_journal_gives_no_sealed_crash() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = crashed_journal(dir.path());
        let recorder = recorder(dir.path());
        assert_eq!(objects(&bytes, &recorder).unwrap().len(), 2);
        bytes[STATE_AT] = 1;
        assert_eq!(objects(&bytes, &recorder).unwrap().len(), 0);
    }
}
