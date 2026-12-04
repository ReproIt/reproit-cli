//! Crash captures of a process whose journal key is gone (decision 176): a
//! process with no supervisor, or a container killed with its supervisor.
//! The next start cannot open the records, but their frames are in clear.
//! It finds the unfinished operations from the frames, and for each one it
//! uploads one sealed crash object: the sealed records of the startup, the
//! operation, and the operations that ended before it, with the record key
//! sealed to `[sink] public_key`. The uploader seals the object again, as it
//! seals any capture. The CLI opens it with `REPROIT_PRIVATE_KEY` and makes
//! the crash capture as the supervisor does (`open`).

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, VecDeque};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reproit_record::limits::{
    CAPTURE_BYTES, PREFIX_BYTES, PREFIX_OPERATIONS, SUBJECTS_PER_CAPTURE, UPLOAD_CAPTURES,
};
use reproit_record::{Capture, CaptureId, CrashKind, CrashSource, Label, Revision};
use serde::{Deserialize, Serialize};

use super::frame::{self, Kind};
use super::seal::RecordKey;
use super::{
    CLEAN, LOSSY_AT, Meta, Record, Recovered, STATE_AT, areas, crash_captures_with, get_u32,
    meta_of, wrapped_of,
};
use crate::buffer::{
    RecordSettings, Recorder, assemble_capture, mark_oversized, now_ms, rules_redactor,
};
use crate::sink::seal::Opener as PrivateKey;

const VERSION: u32 = 1;
/// How a sealed crash object starts. A capture starts another way.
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
    /// The frame token of the operation that the capture targets.
    target: String,
    /// The record key sealed to `[sink] public_key`, in base64.
    record_key: String,
    /// The sealed records with their frames, in the order they were
    /// written, in base64.
    records: Vec<String>,
    /// The subject masks in the frames of the records, for the index.
    subjects: Vec<String>,
}

/// The records of one operation as they are on disk, each with its place
/// in the journal.
#[derive(Default)]
struct Op<'a> {
    records: Vec<(usize, &'a [u8])>,
    bytes: usize,
    fatal: bool,
    /// Reported for memory pressure (`Record::Pressure`), so not a crash.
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
    /// Each begun operation, in the order it began.
    order: Vec<&'a [u8]>,
    /// The last ended operations within the prefix limits, as the reader
    /// keeps them (`buffer::Ring`).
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
                    let op = match walk.open.entry(token) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            walk.order.push(token);
                            entry.insert(Op::default())
                        }
                    };
                    *op = Op::default();
                    op.push(index, record);
                }
                Kind::Input | Kind::Effect | Kind::Incomplete | Kind::Fatal => {
                    if let Some(op) = walk.open.get_mut(token) {
                        op.push(index, record);
                        op.fatal |= frame.kind == Kind::Fatal;
                    }
                }
                Kind::Pressure => {
                    if let Some(op) = walk.open.get_mut(token) {
                        op.pressure = true;
                    }
                }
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

/// The sealed crash objects of an ended journal that no key here opens,
/// each with its store key. `None` when the journal holds no sealed record
/// key, because `[sink] public_key` was not set: then nothing can open it.
pub(crate) fn objects(bytes: &[u8], recorder: &Recorder) -> Option<Vec<(String, Vec<u8>)>> {
    let wrapped = wrapped_of(bytes)?;
    let meta = meta_of(bytes).ok()?;
    if get_u32(bytes, STATE_AT) == CLEAN {
        return Some(Vec::new());
    }
    let walk = Walk::of(bytes);
    let Some(startup) = &walk.startup else {
        return Some(Vec::new());
    };
    // As `crash_captures`: no task, and only the operations that a fatal
    // error names when there is one.
    let mut targets: Vec<_> = (walk.order.iter())
        .filter(|token| !frame::is_task(token))
        .filter_map(|token| Some((*token, walk.open.get(token)?)))
        .filter(|(_, op)| !op.pressure)
        .collect();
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
            target: String::from_utf8_lossy(token).into_owned(),
            record_key: STANDARD.encode(wrapped),
            records: records
                .iter()
                .map(|record| STANDARD.encode(record))
                .collect(),
            subjects: subjects(&records),
        };
        let json = serde_json::to_vec(&object).ok()?;
        (json.len() <= CAPTURE_BYTES).then(|| (format!("captures/{}.json", object.id), json))
    };
    Some(
        targets
            .into_iter()
            .take(UPLOAD_CAPTURES)
            .filter_map(object)
            .collect(),
    )
}

/// The records of the startup, the target, and the newest ended operations
/// that fit in one capture, in the order they were written. `None` when the
/// startup and the target alone do not fit.
fn select<'a>(
    startup: &Op<'a>,
    target: &Op<'a>,
    finished: &VecDeque<Op<'a>>,
) -> Option<Vec<&'a [u8]>> {
    let budget = CAPTURE_BYTES - OBJECT_SLACK_BYTES;
    let mut used = startup.bytes + target.bytes;
    (used <= budget).then_some(())?;
    let mut chosen = vec![startup, target];
    for op in finished.iter().rev() {
        if used + op.bytes > budget {
            break;
        }
        used += op.bytes;
        chosen.push(op);
    }
    let mut records: Vec<_> = chosen
        .into_iter()
        .flat_map(|op| op.records.iter().copied())
        .collect();
    records.sort_unstable_by_key(|(index, _)| *index);
    Some(records.into_iter().map(|(_, record)| record).collect())
}

/// The subject masks in the frames of `records`, sorted, as a capture
/// holds them.
fn subjects(records: &[&[u8]]) -> Vec<String> {
    let frames = records.iter().filter_map(|record| frame::split(record));
    let all: BTreeSet<String> = frames
        .flat_map(|(frame, _)| frame.subjects().map(hex::encode).collect::<Vec<_>>())
        .collect();
    all.into_iter().take(SUBJECTS_PER_CAPTURE).collect()
}

/// The crash capture in `plain`, an object from the sink that
/// `REPROIT_PRIVATE_KEY` opened, when it is a sealed crash object. `None`
/// for any other object, such as a capture. The capture is made as the
/// supervisor makes it: the process ended in a way that no one saw.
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
        ..Recovered::default()
    };
    let mut target = None;
    for text in &object.records {
        let record = base64(text)?;
        // A damaged record is left out, as the reader of a journal does.
        let Some(json) = key.open(&record) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<Record>(&json) else {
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
    let settings = RecordSettings {
        revision: Revision::try_from(object.meta.revision.clone())?,
        runtime: object.meta.runtime.clone(),
        sdk_version: object.meta.sdk_version.clone(),
        fault: None,
    };
    let assemble = |startup, earlier, op, incomplete| {
        let id = |_| Some(object.id.clone());
        assemble_capture(&settings, id, startup, earlier, op, incomplete)
    };
    let how = (CrashSource::Crashed, &CrashKind::Unknown, None, None);
    let mut captures = crash_captures_with(recovered, how, &assemble, &mut |_| true);
    let at = (captures.iter().position(|c| c.target.id == target)).ok_or(missing)?;
    // The supervisor redacts each capture again, which also fills the body
    // digests. Masking a mask changes nothing.
    let mut capture = rules_redactor().redact(captures.swap_remove(at));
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
    use crate::journal::seal::JournalKey;
    use crate::journal::{CrashReporter, Journal, Memory};
    use crate::sink::{SPOOL_RETRY, Store, Uploader, subject_key};
    use crate::test_support::{http_input, keys};

    const SUBJECT: [u8; 16] = [0xab; 16];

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

    /// The process wrote its journal with a key that is gone: no supervisor,
    /// or a container killed with its supervisor.
    fn crashed_journal(dir: &Path) -> Vec<u8> {
        let meta = Meta {
            revision: "abcdef0".into(),
            runtime: "node".into(),
            pid: 3,
            ..Meta::default()
        };
        let key = JournalKey::random().unwrap();
        let journal = Journal::create(dir, &meta, 8 << 20, &key, Some(&keys().0)).unwrap();
        begin(&journal, "startup", &[]);
        end(&journal, "startup");
        journal.end_startup();
        begin(&journal, "h1", &[]);
        end(&journal, "h1");
        begin(&journal, "h2", &[SUBJECT]);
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

    /// Trial 9 follow-up: a crash with no supervisor, or a kill of the whole
    /// container, still gives a capture at the next start, as before decision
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
        let queued = reporter
            .report_ended(&CrashKind::Unknown, Memory::default())
            .queued;
        assert_eq!(queued, 1);
        let left = || std::fs::read_dir(&journals).unwrap().count();
        assert_eq!(left(), 1, "only the crash limit file is left");
        reporter.finish(Duration::from_secs(5));
        // The next process of a crash loop, in the same interval.
        crashed_journal(&journals);
        let next = CrashReporter::new(journals.clone(), recorder(dir.path()), key);
        assert_eq!(
            next.report_ended(&CrashKind::Unknown, Memory::default())
                .queued,
            0
        );
        assert_eq!(left(), 1, "a refused journal is deleted too");
        next.finish(Duration::from_secs(5));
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
            assert_eq!(capture.id.as_str(), id);
            assert_eq!(capture.revision.as_str(), "abcdef0");
            assert_eq!(capture.runtime, "node");
            assert_eq!(capture.crash.as_ref().unwrap().kind, CrashKind::Unknown);
            let error = capture.target.outcome.error.as_ref().unwrap();
            assert_eq!(error.error_type, "crashed:unknown");
            assert_eq!(capture.startup.id.as_str(), "startup");
            assert_eq!(capture.prefix.len(), 1, "h1 ended before the crash");
            let encoded = reproit_record::encode_capture(&capture).unwrap();
            assert_eq!(decode_capture(&encoded).unwrap().id, capture.id);
            let target = capture.target.id.as_str().to_owned();
            if target == "h2" {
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
