//! Tests of the journal: writing, reading, the size limits, and scans.

use serde_json::json;

use reproit_record::Replayability;
use reproit_record::limits::{EFFECTS_PER_OPERATION, PREFIX_BYTES, PREFIX_OPERATIONS};

use super::*;
use crate::buffer::{RecordSettings, Recorder, estimated_size};
use crate::redact::Redactor;
use crate::sink::{SPOOL_RETRY, Store, Uploader};
use crate::test_support::crash_captures;
use crate::test_support::http_input;
use crate::test_support::keys;

/// A recorder that makes crash captures with its own revision, which the
/// journal's revision must replace.
fn recorder(dir: &Path) -> Recorder {
    recorder_with(dir, false)
}

/// `fault_sink`: the upload worker panics at its first queued capture.
fn recorder_with(dir: &Path, fault_sink: bool) -> Recorder {
    let settings = RecordSettings {
        revision: Revision::try_from("1234567".to_owned()).unwrap(),
        runtime: "other".into(),
        sdk_version: "9".into(),
        fault: None,
    };
    let uploader = Uploader::start(
        Store::Local(dir.join("sink")),
        dir.join("spool"),
        SPOOL_RETRY,
        fault_sink,
        Some(keys().0.clone()),
    );
    Recorder::new(
        settings,
        Redactor::new(reproit_record::config::Redact::default()),
        uploader,
    )
}

fn incomplete(capture: &Capture) -> Option<&str> {
    match &capture.replayability {
        Replayability::Incomplete { reason, .. } => Some(reason),
        _ => None,
    }
}

fn meta() -> Meta {
    Meta {
        revision: "abcdef0".into(),
        runtime: "rust".into(),
        sdk_version: "0".into(),
        pid: 7,
        started_at_ms: 1,
        memory_limit_bytes: Some(256 << 20),
        os: Some(reproit_record::Os::Windows),
    }
}

/// A fixed key, so each test reads what it wrote.
fn key() -> JournalKey {
    JournalKey::parse(&"11".repeat(32)).unwrap()
}

fn write(journal: &Journal, record: &Record) {
    journal.write_json(&serde_json::to_vec(record).unwrap());
}

fn id(text: &str) -> OperationId {
    OperationId::try_from(text.to_owned()).unwrap()
}

fn begin(journal: &Journal, operation: &OperationId, input: &Input) {
    write(
        journal,
        &Record::Begin {
            id: operation.clone(),
            name: "GET /x".into(),
            parent: None,
            input: serde_json::to_value(input).unwrap(),
            at_us: Some(1),
            unsampled: false,
        },
    );
}

fn end(journal: &Journal, operation: &OperationId) {
    write(
        journal,
        &Record::End {
            id: operation.clone(),
            status: 200,
            error: None,
            at_us: Some(2),
        },
    );
}

/// A journal with startup done, `h0` finished, and `h1` open with one
/// effect.
fn sample(dir: &Path) -> Journal {
    let journal = Journal::create(dir, &meta(), 32 << 20, &key(), None).unwrap();
    let startup = OperationId::startup();
    begin(&journal, &startup, &Input::Startup {});
    end(&journal, &startup);
    journal.end_startup();
    let input = http_input("GET", "/x", Value::Null);
    begin(&journal, &id("h0"), &input);
    end(&journal, &id("h0"));
    begin(&journal, &id("h1"), &input);
    write(
        &journal,
        &Record::Effect {
            id: id("h1"),
            call: Call::Clock {
                source: "wall".into(),
            },
            result: json!({"ok": 5}),
            at_us: None,
        },
    );
    journal
}

/// The bytes of a journal, also a live one: on Windows the writer's lock
/// blocks reads through another handle, but not a mapping.
fn contents(path: &Path) -> Vec<u8> {
    let file = File::open(path).unwrap();
    memory::map_read(&file).unwrap().to_vec()
}

fn only_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn unfinished_operations_survive_and_become_crash_captures() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let bytes = contents(&only_file(dir.path()));
    let recovered = read(&bytes, Some(&key())).unwrap();
    assert_eq!(recovered.meta, meta());
    assert!(!recovered.clean && !recovered.lossy);
    assert_eq!(recovered.finished.ops.len(), 1);
    assert_eq!(recovered.unfinished.len(), 1);
    assert_eq!(recovered.unfinished[0].operation.effects.len(), 1);
    // The target ran until the process was last alive, so seeded replay
    // starts it among the others as it ran (decision 328). The alive time is
    // wall clock, and the span counts from the origin of the span clock.
    let alive_ms = recovered.alive_ms - recovered.meta.started_at_ms;
    let span = reproit_record::Span {
        start_us: 1,
        end_us: (alive_ms * 1000).max(1),
    };
    let recorder = recorder(&dir.path().join("r"));
    let captures = crash_captures(recovered, CrashSource::Crashed, Some(9), None, &recorder);
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].target.span, Some(span));
    let error = captures[0].target.outcome.error.clone().unwrap();
    assert_eq!(error.error_type, "crashed:unknown");
    assert_eq!(error.route, "GET /x");
    assert_eq!(captures[0].prefix.len(), 1);
    let crash = captures[0].crash.as_ref().unwrap();
    assert_eq!(crash.memory_limit_bytes, Some(256 << 20));
    assert_eq!(crash.peak_memory_bytes, Some(9));
    assert_eq!(captures[0].revision.as_str(), "abcdef0");
    assert_eq!(captures[0].runtime, "rust");
    assert_eq!(captures[0].sdk_version, "0");
    // Regression (decision 339): the system that wrote the journal, not the reader's.
    assert_eq!(captures[0].os, Some(reproit_record::Os::Windows));
    assert!(incomplete(&captures[0]).is_none());
    journal.mark_clean();
    assert!(
        read(&contents(&only_file(dir.path())), Some(&key()))
            .unwrap()
            .clean
    );
}

#[test]
fn a_fatal_error_selects_its_operation() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    begin(&journal, &id("h2"), &http_input("GET", "/y", Value::Null));
    let error = ErrorIdentity {
        error_type: "panic".into(),
        frame: "src/routes.rs:9".into(),
        route: "GET /x".into(),
        function: String::new(),
        message: "boom".into(),
    };
    let bytes = contents(&only_file(dir.path()));
    assert_eq!(read(&bytes, Some(&key())).unwrap().unfinished.len(), 2);
    write(
        &journal,
        &Record::Fatal {
            id: Some(id("h2")),
            error: error.clone(),
        },
    );
    let bytes = contents(&only_file(dir.path()));
    let recorder = recorder(&dir.path().join("r"));
    let captures = crash_captures(
        read(&bytes, Some(&key())).unwrap(),
        CrashSource::Crashed,
        None,
        None,
        &recorder,
    );
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].target.id.as_str(), "h2");
    assert_eq!(
        captures[0].target.outcome.error.as_ref().unwrap().frame,
        "src/routes.rs:9"
    );
    assert!(incomplete(&captures[0]).is_none());
    let skipped = crash_captures(
        read(&bytes, Some(&key())).unwrap(),
        CrashSource::Crashed,
        None,
        Some(&HashSet::from([id("h2")])),
        &recorder,
    );
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].target.id.as_str(), "h1");
}

#[test]
fn a_node_raw_body_is_encoded_and_a_torn_record_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let begin = json!({"t": "begin", "id": "h9", "name": "POST /n", "parent": null,
        "input": {"kind": "http", "input": {"method": "POST", "path": "/n",
        "headers": [["host", "app.test"]], "body": {"raw": "", "content_type": null}}}});
    journal.write_json(begin.to_string().as_bytes());
    // Decision 209: the body record has no headers, and the begin's stay.
    let raw = json!({"t": "input", "id": "h9", "name": "POST /n",
        "input": {"kind": "http", "input": {"method": "POST", "path": "/n",
        "headers": [], "body": {"raw": "eyJhIjoxfQ==", "content_type": "application/json"}}}});
    journal.write_json(raw.to_string().as_bytes());
    let path = only_file(dir.path());
    let mut bytes = contents(&path);
    let recovered = read(&bytes, Some(&key())).unwrap();
    let node = &recovered.unfinished[1].operation;
    let Input::Http { body, headers, .. } = &node.input else {
        panic!("not http");
    };
    assert_eq!(headers, &[("host".to_owned(), "app.test".to_owned())]);
    assert_eq!(
        *body,
        Body::Json {
            value: json!({"a": 1})
        }
    );
    // A length that runs past the area, as a torn write leaves it.
    let at = HEADER_BYTES + STARTUP_BYTES;
    let mut position = at;
    while get_u32(&bytes, position) != 0 {
        position += 4 + get_u32(&bytes, position);
    }
    let half = half_bytes(bytes.len());
    put_u32(&mut bytes, position, half);
    assert_eq!(read(&bytes, Some(&key())).unwrap().unfinished.len(), 2);
}

#[test]
fn the_journal_size_holds_at_and_beyond_its_bounds() {
    use reproit_record::limits::{JOURNAL_MIB, JOURNAL_MIB_MIN};
    const MIB: u64 = 1 << 20;
    let bytes = |mib: u32| usize::try_from(u64::from(mib) * MIB).unwrap();
    assert_eq!(JOURNAL_MIB, 256);
    assert_eq!(size_for(None, JOURNAL_MIB), 256 << 20);
    // `[capture] journal_mib` at its bounds. Config rejects values beyond
    // them, and the size rule still holds the maximum.
    assert_eq!(size_for(None, JOURNAL_MIB_MIN), bytes(16));
    assert_eq!(size_for(None, JOURNAL_MIB_MAX), bytes(16_384));
    assert_eq!(size_for(None, JOURNAL_MIB_MAX + 1), bytes(16_384));
    // At most an eighth of the cgroup memory limit.
    let configured = u64::from(JOURNAL_MIB_MAX) * MIB;
    assert_eq!(
        size_for(Some(8 * configured), JOURNAL_MIB_MAX),
        bytes(16_384)
    );
    assert_eq!(
        size_for(Some(8 * configured - 8), JOURNAL_MIB_MAX),
        bytes(16_384) - 1
    );
    assert_eq!(size_for(Some(8 * 256 * MIB + 8), JOURNAL_MIB), 256 << 20);
    assert_eq!(size_for(Some(256 << 20), 1024), 32 << 20);
    // And at least the minimum, 16 MiB (decision 231). A 512 MiB container
    // (trial 18) gets 64 MiB by default, and 16 MiB with `journal_mib = 16`.
    assert_eq!(size_for(Some(512 * MIB), JOURNAL_MIB), bytes(64));
    assert_eq!(size_for(Some(512 * MIB), JOURNAL_MIB_MIN), bytes(16));
    assert_eq!(size_for(Some(8 * JOURNAL_MIN_BYTES), 64), 16 << 20);
    assert_eq!(size_for(Some(8 * JOURNAL_MIN_BYTES - 8), 64), 16 << 20);
    assert_eq!(size_for(Some(64 * MIB), JOURNAL_MIB), 16 << 20);
    assert!(sized(JOURNAL_MIN_BYTES) && !sized(JOURNAL_MIN_BYTES - 1));
    assert!(sized(configured) && !sized(configured + 1));
    let journal = |len: usize| {
        let mut bytes = vec![0; len];
        bytes[..MAGIC.len()].copy_from_slice(MAGIC);
        put_u32(&mut bytes, META_AT, 2);
        bytes[META_AT + 4..META_AT + 6].copy_from_slice(b"{}");
        match header(&bytes, None) {
            Err(Unreadable::NotAJournal(error)) => Err(error.contains("not a journal")),
            _ => Ok(()),
        }
    };
    // The metadata is not valid, so a size that passes gives Err(false).
    let min = usize::try_from(JOURNAL_MIN_BYTES).unwrap();
    assert_eq!(journal(min), Err(false));
    assert_eq!(journal(min - 1), Err(true));
}

/// A sealed record with no ID (as these are) has a frame of 3 bytes.
const FRAMED: usize = OVERHEAD + 3;

#[test]
fn the_journal_limit_holds_at_and_beyond_its_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::create(dir.path(), &meta(), 32 << 20, &key(), None).unwrap();
    let length = std::fs::metadata(only_file(dir.path())).unwrap().len();
    assert_eq!(length, 32 << 20);
    let half = half_bytes(32 << 20);
    // The startup area takes a record that fills it exactly.
    journal.write_json(&vec![b' '; STARTUP_BYTES - 4 - FRAMED]);
    let bytes = contents(&only_file(dir.path()));
    assert_eq!(get_u32(&bytes, LOSSY_AT), 0);
    journal.write_json(b"1");
    let bytes = contents(&only_file(dir.path()));
    assert_eq!(
        get_u32(&bytes, LOSSY_AT),
        1,
        "one byte beyond the startup area"
    );
    // In the ring, a record of a whole half fits, and one byte more does not.
    let journal = Journal::create(&dir.path().join("b"), &meta(), 32 << 20, &key(), None).unwrap();
    journal.end_startup();
    journal.write_json(&vec![b' '; half - 4 - FRAMED]);
    journal.write_json(&vec![b' '; half - 3 - FRAMED]);
    let path = only_file(&dir.path().join("b"));
    let bytes = contents(&path);
    assert_eq!(get_u32(&bytes, HEADER_BYTES + STARTUP_BYTES), half - 4);
    assert_eq!(get_u32(&bytes, LOSSY_AT), 1);
}

#[test]
fn the_ring_keeps_the_older_half_and_drops_older_records() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let pad = "x".repeat(40_000);
    let request = |index: usize| {
        let mut input = http_input("GET", "/x", json!({"pad": pad}));
        if let Input::Http { headers, .. } = &mut input {
            headers.push(("x-request-id".into(), format!("req-{index}-end")));
        }
        input
    };
    // Fill well past two halves: the first operations are overwritten.
    let count = 2 + 3 * half_bytes(journal.view().unwrap().len()) / 40_000;
    for index in 2..count {
        let operation = id(&format!("h{index}"));
        begin(&journal, &operation, &request(index));
        end(&journal, &operation);
    }
    let bytes = contents(&only_file(dir.path()));
    let recovered = read(&bytes, Some(&key())).unwrap();
    assert!(recovered.startup.is_some(), "startup is never overwritten");
    assert_eq!(recovered.finished.ops.len(), PREFIX_OPERATIONS);
    let last = format!("h{}", count - 1);
    assert_eq!(recovered.finished.ops.back().unwrap().0.id.as_str(), last);
    assert!(!recovered.lossy);
}

#[test]
fn the_prefix_holds_at_most_the_prefix_bytes() {
    assert_eq!(PREFIX_BYTES, 4 * 1024 * 1024);
    let operation = |index: usize| Operation {
        id: id(&format!("h{index}")),
        name: "GET /x".into(),
        parent: None,
        input: http_input("GET", "/x", json!({"pad": "x".repeat(100_000)})),
        effects: vec![],
        outcome: Outcome::undigested(200, vec![], Body::Empty, None),
        span: None,
    };
    let size = estimated_size(&operation(10));
    let fit = PREFIX_BYTES / size;
    assert!(fit < PREFIX_OPERATIONS, "the byte limit must bind first");
    let mut ring = Ring::default();
    (10..60).for_each(|index| drop(ring.push(operation(index))));
    let kept = ring.operations();
    let total: usize = kept.iter().map(estimated_size).sum();
    // At the limit: as many as fit. Beyond it: one more does not.
    assert_eq!(kept.len(), fit);
    assert!(total <= PREFIX_BYTES && total + size > PREFIX_BYTES);
    assert_eq!(kept.last().unwrap().id.as_str(), "h59");
}

#[test]
fn scan_reads_only_ended_journals_and_deletes_them() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    assert!(
        scan(dir.path(), true, Some(&key()), &mut |_| false).is_empty(),
        "a live journal is locked"
    );
    assert_eq!(
        scan(dir.path(), false, Some(&key()), &mut |_| false).len(),
        1
    );
    drop(journal);
    let ended = scan(dir.path(), true, Some(&key()), &mut |_| false);
    assert_eq!(ended.len(), 1);
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

/// Trial 10: a crash loop under `restart: on-failure` filled the bucket,
/// because crash captures had no limit. Each reporter here stands for one
/// process: the limit holds across them through the journal directory.
#[test]
fn a_crash_loop_gives_one_capture_per_group_per_interval() {
    let dir = tempfile::tempdir().unwrap();
    let journals = dir.path().join("journal");
    let crash = |expected: Ended| {
        let journal = sample(&journals);
        // h2 is the same group as h1. h3 has another route.
        begin(&journal, &id("h2"), &http_input("GET", "/x", Value::Null));
        let other = Record::Begin {
            id: id("h3"),
            name: "GET /y".into(),
            parent: None,
            input: serde_json::to_value(http_input("GET", "/y", Value::Null)).unwrap(),
            at_us: Some(1),
            unsampled: false,
        };
        write(&journal, &other);
        drop(journal);
        let recorder = recorder(&dir.path().join("r"));
        let reporter = CrashReporter::new(journals.clone(), recorder, Some(key()));
        assert_eq!(reporter.report_ended(), expected);
        reporter
            .recorder
            .uploader()
            .drain(std::time::Duration::from_secs(5));
        let left = std::fs::read_dir(&journals).unwrap().flatten();
        let names: Vec<_> = left.map(|entry| entry.file_name()).collect();
        assert_eq!(names, ["crash-limit.json"], "the journal is deleted");
    };
    let ended = |queued, limited| Ended {
        journals: 1,
        queued,
        limited,
        reported: 0,
    };
    crash(ended(2, 1));
    crash(ended(0, 3));
    let uploaded = std::fs::read_dir(dir.path().join("r/sink/captures")).unwrap();
    assert_eq!(uploaded.count(), 2);
}

/// Trial 12: a kill of the app with no request in flight gave no capture
/// and no line. The reporter now counts the journal, so the caller logs one
/// line that says why there is no capture.
#[test]
fn an_idle_crash_is_counted_with_no_capture() {
    let dir = tempfile::tempdir().unwrap();
    let journals = dir.path().join("journal");
    let journal = sample(&journals);
    end(&journal, &id("h1"));
    drop(journal);
    let reporter = CrashReporter::new(journals, recorder(&dir.path().join("r")), Some(key()));
    let ended = reporter.report_ended();
    let idle = Ended {
        journals: 1,
        queued: 0,
        limited: 0,
        reported: 0,
    };
    assert_eq!(ended, idle);
    let none = "no operation was in flight, so there is no crash capture";
    assert_eq!(ended.summary(), none);
    let both = Ended {
        journals: 1,
        queued: 1,
        limited: 15,
        reported: 0,
    };
    let held = "15 held back by the crash limit (one capture per crash group per minute)";
    assert_eq!(both.summary(), format!("1 crash capture, {held}"));
    let refused = Ended { queued: 0, ..both };
    assert_eq!(refused.summary(), format!("no crash capture: {held}"));
}

/// Step 14: the app reports memory pressure itself.
/// One episode gives one `memory_pressure` capture, and the journal marks
/// the operation, so the next start does not report it again as a crash:
/// with the key, and as a sealed crash object without it.
#[test]
fn the_app_reports_memory_pressure_once_and_not_again_as_a_crash() {
    use crate::memory::{Cgroup, MEMORY_POLL};
    let dir = tempfile::tempdir().unwrap();
    let mut recorder = recorder(&dir.path().join("r"));
    recorder.journal_spec = Some((dir.path().join("journal"), meta(), 16 << 20, key()));
    recorder.open_journal(None);
    let recorder: &'static Recorder = Box::leak(Box::new(recorder));
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    let input = http_input("GET", "/x", Value::Null);
    recorder.begin(id("h1"), "GET /x".into(), None, input);
    let view = || recorder.journal().unwrap().view().unwrap();
    assert_eq!(read(&view(), Some(&key())).unwrap().unfinished.len(), 1);
    let group = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &str| std::fs::write(group.path().join(file), text).unwrap();
    write("memory.max", "1000\n");
    write("memory.current", "100\n");
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let wait = move |poll| stopped.recv_timeout(poll).ok();
    let watch = recorder.watch_memory_of(Cgroup(group.path().to_path_buf()), wait, || {});
    let captures = dir.path().join("r/sink/captures");
    let count = || std::fs::read_dir(&captures).map_or(0, Iterator::count);
    for reading in ["950", "990", "899", "100"] {
        write("memory.current", reading);
        std::thread::sleep(MEMORY_POLL * 4);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(MEMORY_POLL);
    }
    stop.send(()).unwrap();
    assert_eq!(watch.unwrap().join().unwrap(), Some(()));
    let names: Vec<_> = std::fs::read_dir(&captures).unwrap().flatten().collect();
    assert_eq!(names.len(), 1, "one capture for one episode");
    let capture = crate::test_support::opened(&std::fs::read(names[0].path()).unwrap());
    let error = capture.target.outcome.error.unwrap();
    assert_eq!(error.error_type, "memory_pressure");
    assert_eq!(read(&view(), Some(&key())).unwrap().unfinished.len(), 0);
    let objects = sealed_crash::objects(&view(), recorder).unwrap();
    assert!(objects.is_empty(), "no sealed crash object for h1");
}

/// Decision 216: the Node.js SDK queues the journal records of an event loop
/// turn. The watch runs `before_report` first, so the records that it writes
/// are in the pressure capture, and the mark follows them.
#[test]
fn records_written_before_a_pressure_report_are_in_its_capture() {
    use crate::memory::{Cgroup, MEMORY_POLL};
    let dir = tempfile::tempdir().unwrap();
    let mut recorder = recorder(&dir.path().join("r"));
    recorder.journal_spec = Some((dir.path().join("journal"), meta(), 16 << 20, key()));
    recorder.open_journal(None);
    let recorder: &'static Recorder = Box::leak(Box::new(recorder));
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    let group = tempfile::tempdir().unwrap();
    std::fs::write(group.path().join("memory.max"), "1000\n").unwrap();
    std::fs::write(group.path().join("memory.current"), "950\n").unwrap();
    // The queued turn: the begin record of a request not written yet.
    let queued = move || {
        let input = http_input("GET", "/queued", Value::Null);
        recorder.begin(id("h1"), "GET /queued".into(), None, input);
    };
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let wait = move |poll| stopped.recv_timeout(poll).ok();
    let watch = recorder.watch_memory_of(Cgroup(group.path().to_path_buf()), wait, queued);
    let captures = dir.path().join("r/sink/captures");
    let count = || std::fs::read_dir(&captures).map_or(0, Iterator::count);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(MEMORY_POLL);
    }
    stop.send(()).unwrap();
    assert_eq!(watch.unwrap().join().unwrap(), Some(()));
    let names: Vec<_> = std::fs::read_dir(&captures).unwrap().flatten().collect();
    assert_eq!(names.len(), 1, "the queued request has a capture");
    let capture = crate::test_support::opened(&std::fs::read(names[0].path()).unwrap());
    assert_eq!(capture.target.id, id("h1"));
    let view = recorder.journal().unwrap().view().unwrap();
    assert_eq!(
        read(&view, Some(&key())).unwrap().unfinished.len(),
        0,
        "h1 is marked"
    );
}

/// Step 14: in 1 of 3 OOM kills on Kubernetes, the journal had the pressure
/// mark while the capture was only in memory. The kill lost the capture, and
/// the mark stopped the crash report. Here the first upload worker dies at
/// its first queued capture, so a capture only in memory is lost as in a
/// kill. The capture must be on disk before the mark.
#[test]
fn a_kill_after_the_pressure_mark_still_reports_the_operation() {
    let dir = tempfile::tempdir().unwrap();
    let (journals, store) = (dir.path().join("journal"), dir.path().join("r"));
    let mut killed = recorder_with(&store, true);
    killed.journal_spec = Some((journals.clone(), meta(), 16 << 20, key()));
    killed.open_journal(None);
    killed.begin(id("startup"), "startup".into(), None, Input::Startup {});
    killed.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    let input = http_input("GET", "/x", Value::Null);
    killed.begin(id("h1"), "GET /x".into(), None, input);
    let memory = Memory {
        limit_bytes: Some(1_000),
        peak_bytes: Some(950),
    };
    let mut reporter = CrashReporter::new(journals.clone(), &killed, Some(key()));
    assert_eq!(reporter.report_pressure(memory), 1);
    // The kill: the journal lock goes, and nothing in memory is uploaded.
    drop(reporter);
    drop(killed);
    let next = CrashReporter::new(journals, recorder(&store), Some(key()));
    assert_eq!(
        next.report_ended().queued,
        0,
        "the mark stops a second report"
    );
    let captures = store.join("sink/captures");
    let count = || std::fs::read_dir(&captures).map_or(0, Iterator::count);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let names: Vec<_> = std::fs::read_dir(&captures).unwrap().flatten().collect();
    assert_eq!(names.len(), 1, "the spooled pressure capture, once");
    let capture = crate::test_support::opened(&std::fs::read(names[0].path()).unwrap());
    assert_eq!(capture.target.id, id("h1"));
    assert_eq!(
        capture.target.outcome.error.unwrap().error_type,
        "memory_pressure"
    );
}

/// Trial 44: an out-of-memory kill of a container with a 160 MiB limit,
/// with a request in flight. The pressure watch gave the request a
/// `memory_pressure` capture and marked it, then the kernel killed the app.
/// The next start ran with no limit, so it would make a journal of another
/// size. It said that no operation was in flight, and the trial took the
/// OOM kill as lost. It counts the marked operation, with the key of the
/// killed process and without it (decision 315).
#[test]
fn a_kill_after_a_pressure_report_says_the_operation_was_captured() {
    use crate::buffer::capture_rules;
    let limit = Some(160 << 20);
    let bytes = size_for(limit, capture_rules().journal_mib);
    assert_ne!(bytes, size_for(None, capture_rules().journal_mib));
    let killed_journal = |journals: &Path, store: &Path| {
        let mut killed = recorder(store);
        let meta = Meta {
            memory_limit_bytes: limit,
            ..meta()
        };
        killed.journal_spec = Some((journals.to_path_buf(), meta, bytes, key()));
        killed.open_journal(None);
        killed.begin(id("startup"), "startup".into(), None, Input::Startup {});
        killed.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
        let input = http_input("POST", "/customers", Value::Null);
        killed.begin(id("h1"), "POST /customers".into(), None, input);
        let memory = Memory {
            limit_bytes: limit,
            peak_bytes: Some(150 << 20),
        };
        let mut reporter = CrashReporter::new(journals.to_path_buf(), &killed, Some(key()));
        assert_eq!(reporter.report_pressure(memory), 1);
        killed.uploader().drain(std::time::Duration::from_secs(5));
    };
    let reported = Ended {
        journals: 1,
        queued: 0,
        limited: 0,
        reported: 1,
    };
    // With the key of the killed process, as in tests, and with a key that
    // does not open the journal, as in production.
    let other = JournalKey::random().unwrap();
    for next_key in [key(), other] {
        let dir = tempfile::tempdir().unwrap();
        let (journals, store) = (dir.path().join("journal"), dir.path().join("r"));
        killed_journal(&journals, &store);
        let next = CrashReporter::new(journals, recorder(&store), Some(next_key));
        let ended = next.report_ended();
        assert_eq!(ended, reported);
        let line = ended.summary();
        assert!(!line.contains("no operation was in flight"), "{line}");
        let said = "no new crash capture: 1 operation in flight already had a memory_pressure \
                    capture before the end";
        assert_eq!(line, said);
        // The drain of the killed process does not wait for its spool, so
        // the next process can send the capture from the spool after this
        // point. That takes longer on Windows.
        let captures = store.join("sink/captures");
        let count = || std::fs::read_dir(&captures).map_or(0, Iterator::count);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(count(), 1, "the memory_pressure capture");
    }
}

/// Trial 20: a query that waited on a locked table when the process was
/// killed. Its pending record makes it a pending effect with the time from
/// its start to the last alive time, and a call that ended is not pending.
#[test]
fn a_call_with_no_result_at_the_crash_is_pending() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let query = Call::Database {
        system: reproit_record::System::Postgres,
        sql: "SELECT id FROM customers WHERE email = $1".into(),
        params: vec![json!("redacted-1@redacted.invalid")],
    };
    let pending = |call: &Call, at_ms: u64| {
        let id = id("h1");
        write(
            &journal,
            &Record::Pending {
                id,
                call: call.clone(),
                at_ms,
            },
        );
    };
    let ended = Call::Clock {
        source: "wall".into(),
    };
    pending(&ended, 1);
    write(
        &journal,
        &Record::Effect {
            id: id("h1"),
            call: ended,
            result: json!({"ok": 6}),
            at_us: Some(7),
        },
    );
    pending(&query, crate::buffer::now_ms() - 2_000);
    journal.touch();
    let bytes = contents(&only_file(dir.path()));
    let recovered = read(&bytes, Some(&key())).unwrap();
    let recorder = recorder(&dir.path().join("r"));
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    let effects = &captures[0].target.effects;
    assert_eq!(effects.len(), 3, "{effects:?}");
    assert_eq!(effects[1].waited_ms(), None);
    // The capture keeps the time of the journal record (decision 283).
    assert_eq!(effects[1].at_us, Some(7));
    assert_eq!(
        (&effects[2].call, effects[2].result()),
        (&query, &Value::Null)
    );
    let waited = effects[2].waited_ms().unwrap();
    assert!((2_000..2_500).contains(&waited), "{waited}");
    // Replay waits from the start of the target to the last alive time,
    // which holds the wait of the call (decision 348).
    let span = captures[0].target.span.unwrap();
    let to_crash_ms = (span.end_us - span.start_us) / 1000;
    assert!(to_crash_ms >= waited, "{to_crash_ms} {waited}");
    assert_eq!(captures[0].pending_wait_ms(), Some(to_crash_ms));
    assert!(incomplete(&captures[0]).is_none());
}

/// Decision 246: a call that ends before the tick gets no pending record,
/// and a call that still waits at the tick gets one with its start time.
#[test]
fn only_a_call_in_flight_at_the_tick_gets_a_pending_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut recorder = recorder(&dir.path().join("r"));
    recorder.journal_spec = Some((dir.path().join("journal"), meta(), 16 << 20, key()));
    recorder.open_journal(None);
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    let input = http_input("GET", "/x", Value::Null);
    recorder.begin(id("h1"), "GET /x".into(), None, input);
    let query = |n: u64| Call::Database {
        system: reproit_record::System::Postgres,
        sql: format!("SELECT {n}"),
        params: vec![],
    };
    let fast = recorder.pending(&id("h1"), &query(1)).unwrap();
    recorder.settled(fast, true);
    recorder.effect(&id("h1"), query(1), json!({"ok": {"rows": []}}));
    let clock = Call::Clock {
        source: "wall".into(),
    };
    assert_eq!(
        recorder.pending(&id("h1"), &clock),
        None,
        "a clock read never waits"
    );
    let slow = recorder.pending(&id("h1"), &query(2)).unwrap();
    // Two ticks write one record.
    recorder.write_pending();
    recorder.write_pending();
    let view = recorder.journal().unwrap().view().unwrap().to_vec();
    let recovered = read(&view, Some(&key())).unwrap();
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    let effects = &captures[0].target.effects;
    assert_eq!(effects.len(), 2, "{effects:?}");
    assert_eq!(
        (&effects[0].call, effects[0].waited_ms()),
        (&query(1), None)
    );
    assert_eq!(effects[1].call, query(2));
    assert!(effects[1].waited_ms().is_some());
    // A dropped call settles its pending record, so a crash does not show it
    // as waiting (decision 283).
    recorder.settled(slow, false);
    assert!(recorder.in_flight.lock().unwrap().is_empty());
    let view = recorder.journal().unwrap().view().unwrap().to_vec();
    let recovered = read(&view, Some(&key())).unwrap();
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    let effects = &captures[0].target.effects;
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert_eq!(captures[0].pending_wait_ms(), None);
    assert!(
        effects[0].at_us.is_some(),
        "the effect record holds its time"
    );
}

/// Trial 21: Fastify logs `request completed` after the response, and the
/// log line reads the clock. The Node.js SDK keeps that effect in the
/// finished operation, so the reader keeps it too, also for the startup
/// (decision 255). An effect of an operation that the journal never began
/// is dropped.
#[test]
fn an_effect_after_the_end_record_stays_in_its_operation() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let clock = |operation: &str, ms: u64| Record::Effect {
        id: id(operation),
        call: Call::Clock {
            source: "wall".into(),
        },
        result: json!({ "ok": ms }),
        at_us: Some(ms),
    };
    for (operation, ms) in [("h0", 7), ("startup", 8), ("h9", 9)] {
        write(&journal, &clock(operation, ms));
    }
    let recovered = read(&contents(&only_file(dir.path())), Some(&key())).unwrap();
    let h0 = &recovered.finished.ops[0].0;
    assert_eq!(h0.id.as_str(), "h0");
    let results = |op: &Operation| {
        op.effects
            .iter()
            .map(|e| e.result().clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(results(h0), [json!({"ok": 7})]);
    // A late effect keeps its time too (decision 283).
    assert_eq!(h0.effects[0].at_us, Some(7));
    assert_eq!(
        results(recovered.startup.as_ref().unwrap()),
        [json!({"ok": 8})]
    );
    assert_eq!(recovered.unfinished[0].operation.effects.len(), 1);
    let recorder = recorder(&dir.path().join("r"));
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    assert_eq!(captures[0].prefix[0].effects[0].seq, 0);
}

/// Trial 33: a request retried its write in a transaction while a lock was
/// held, and was killed. The journal held more effects than the limit, so
/// the CLI refused the capture everywhere. The capture keeps the limit, the
/// call that waited at the crash, and the reason (decision 302).
#[test]
fn an_operation_over_the_effect_limit_gives_a_valid_incomplete_capture() {
    let dir = tempfile::tempdir().unwrap();
    let journal = sample(dir.path());
    let clock = Call::Clock {
        source: "wall".into(),
    };
    for n in 0..1_100 {
        let (id, call, result) = (id("h1"), clock.clone(), json!({"ok": n}));
        let at_us = None;
        write(
            &journal,
            &Record::Effect {
                id,
                call,
                result,
                at_us,
            },
        );
    }
    let query = Call::Database {
        system: reproit_record::System::Postgres,
        sql: "UPDATE customers SET name = $1".into(),
        params: vec![],
    };
    let at_ms = crate::buffer::now_ms() - 2_000;
    write(
        &journal,
        &Record::Pending {
            id: id("h1"),
            call: query.clone(),
            at_ms,
        },
    );
    journal.touch();
    let recovered = read(&contents(&only_file(dir.path())), Some(&key())).unwrap();
    let recorder = recorder(&dir.path().join("r"));
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    let effects = &captures[0].target.effects;
    assert_eq!(effects.len(), EFFECTS_PER_OPERATION);
    let last = effects.last().unwrap();
    assert_eq!(last.call, query);
    assert!(last.waited_ms().is_some(), "the call that waited stays");
    let reason = "more than 1024 effects";
    assert_eq!(incomplete(&captures[0]), Some(reason));
    assert_eq!(captures[0].replayability.cut(), [id("h1")], "decision 306");
    // A next start redacts, which fills the body digests.
    let capture = crate::buffer::rules_redactor().redact(captures[0].clone());
    let encoded = reproit_record::encode_capture(&capture).unwrap();
    reproit_record::decode_capture(&encoded).unwrap();
}

/// Trial 33: an answer above the effect limit has no effect record, so its
/// pending record must be settled, or a crash shows a call that never
/// waited. The journal says why the operation is incomplete.
#[test]
fn an_answer_above_the_effect_limit_settles_its_pending_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut recorder = recorder(&dir.path().join("r"));
    recorder.journal_spec = Some((dir.path().join("journal"), meta(), 16 << 20, key()));
    recorder.open_journal(None);
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    let input = http_input("GET", "/x", Value::Null);
    recorder.begin(id("h1"), "GET /x".into(), None, input);
    let clock = Call::Clock {
        source: "wall".into(),
    };
    for n in 0..EFFECTS_PER_OPERATION {
        recorder.effect(&id("h1"), clock.clone(), json!({"ok": n}));
    }
    let query = Call::Database {
        system: reproit_record::System::Postgres,
        sql: "SELECT 1".into(),
        params: vec![],
    };
    let ticket = recorder.pending(&id("h1"), &query).unwrap();
    recorder.write_pending();
    recorder.settled(ticket, true);
    recorder.effect(&id("h1"), query, json!({"ok": {"rows": []}}));
    let view = recorder.journal().unwrap().view().unwrap().to_vec();
    let recovered = read(&view, Some(&key())).unwrap();
    let captures = crash_captures(recovered, CrashSource::Crashed, None, None, &recorder);
    let effects = &captures[0].target.effects;
    assert_eq!(effects.len(), EFFECTS_PER_OPERATION);
    assert!(effects.iter().all(|effect| effect.waited_ms().is_none()));
    let reason = "more than 1024 effects";
    assert_eq!(incomplete(&captures[0]), Some(reason));
    assert_eq!(captures[0].replayability.cut(), [id("h1")], "decision 306");
}
