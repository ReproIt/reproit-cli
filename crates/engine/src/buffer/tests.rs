#[test]
fn a_missing_or_invalid_revision_names_the_variable() {
    assert_eq!(
        super::record_revision("abcdef0").unwrap().as_str(),
        "abcdef0"
    );
    for bad in ["0", "ABCDEF0", "not-a-sha"] {
        let reason = super::record_revision(bad).unwrap_err();
        assert!(reason.contains("REPROIT_REVISION"), "{reason}");
    }
}

use reproit_record::config::JsonPath;
use reproit_record::{Body, ErrorIdentity, digest};
use serde_json::json;

use super::*;
use crate::sink::Store;
use crate::test_support::http_input;
use crate::test_support::{keys, opened};
use reproit_record::System;

fn recorder(dir: &std::path::Path) -> Recorder {
    let settings = RecordSettings {
        revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
        runtime: "test".into(),
        sdk_version: "0".into(),
        fault: None,
    };
    let fields = vec![JsonPath::try_from("$.email".to_owned()).unwrap()];
    let rules = reproit_record::config::Redact {
        fields,
        ..Default::default()
    };
    Recorder::new(
        settings,
        Redactor::new(rules),
        Uploader::start(
            Store::Local(dir.to_path_buf()),
            dir.join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        ),
    )
}

fn id(text: &str) -> OperationId {
    OperationId::try_from(text.to_owned()).unwrap()
}

fn run(
    recorder: &Recorder,
    op: &str,
    status: u16,
    error: Option<ErrorIdentity>,
) -> Option<CaptureId> {
    recorder.begin(
        id(op),
        "POST /todos".into(),
        None,
        http_input("POST", "/todos", json!({"email": "a@b.io"})),
    );
    recorder.effect(
        &id(op),
        Call::Clock {
            source: "wall".into(),
        },
        json!(1),
    );
    recorder.end(&id(op), Outcome::new(status, vec![], Body::Empty, error))
}

fn wait_for_file(path: &std::path::Path) -> Vec<u8> {
    for _ in 0..300 {
        if let Ok(bytes) = std::fs::read(path) {
            return bytes;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("{} was not written", path.display());
}

#[test]
fn failure_capture_has_startup_prefix_and_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = recorder(dir.path());
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    for index in 0..3 {
        run(&recorder, &format!("h{index}"), 201, None);
    }
    let failure = run(&recorder, "h9", 500, None).expect("failure is captured");
    let bytes = wait_for_file(&dir.path().join(format!("captures/{failure}.json")));
    let capture = opened(&bytes);
    assert_eq!(capture.label, Label::Failure);
    // Both SDKs record through here, so each capture names its system (decision 339).
    assert!(
        capture
            .os
            .is_some_and(|os| Some(os) == reproit_record::Os::HOST)
    );
    assert_eq!(capture.prefix.len(), 3);
    assert_eq!(capture.startup.id.as_str(), "startup");
    assert!(
        !encode_capture(&capture)
            .unwrap()
            .windows(6)
            .any(|w| w == b"a@b.io")
    );
}

/// Decision 344: a made ID starts with `f-` or `s-` and the capture time, so it
/// parses as a `CaptureId`, which no command name does.
#[test]
fn every_made_id_is_a_tag_a_dash_and_digits() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = recorder(dir.path());
    for (label, tag) in [(Label::Failure, "f-"), (Label::Success, "s-")] {
        for _ in 0..100 {
            let id = recorder.capture_id(label).unwrap().to_string();
            let time = id[2..].split('-').next().unwrap();
            assert!(id.starts_with(tag), "{id}");
            assert!(
                time.len() >= 13 && time.bytes().all(|b| b.is_ascii_digit()),
                "{id}"
            );
            assert!(CaptureId::try_from(id.clone()).is_ok(), "{id}");
        }
    }
}

#[test]
fn fault_names_parse_in_lowercase_only() {
    let parse = |name: &str| serde_json::from_value::<Fault>(json!(name)).ok();
    assert_eq!(parse("begin"), Some(Fault::Begin));
    assert_eq!(parse("effect"), Some(Fault::Effect));
    assert_eq!(parse("end"), Some(Fault::End));
    assert_eq!(parse("sink"), Some(Fault::Sink));
    assert_eq!(parse("Begin"), None);
    assert_eq!(parse("other"), None);
}

#[test]
fn second_failure_with_same_identity_is_rate_limited() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = recorder(dir.path());
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    assert!(run(&recorder, "h1", 500, None).is_some());
    assert!(run(&recorder, "h2", 500, None).is_none());
}

fn operation(op: &str) -> Operation {
    Operation {
        id: id(op),
        name: "x".into(),
        parent: None,
        input: Input::Task {},
        effects: vec![],
        outcome: Outcome::new(200, vec![], Body::Empty, None),
        span: None,
    }
}

#[test]
fn ring_holds_at_most_the_prefix_limit() {
    let mut ring = Ring::default();
    for index in 0..PREFIX_OPERATIONS + 5 {
        ring.push(operation(&format!("h{index}")));
    }
    assert_eq!(ring.ops.len(), PREFIX_OPERATIONS);
    assert_eq!(ring.ops.front().unwrap().0.id.as_str(), "h5");
}

/// A recorder whose startup ended, and its failure captures by prefix.
fn started(dir: &std::path::Path) -> Recorder {
    let recorder = recorder(dir);
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    recorder
}

fn failure_capture(dir: &std::path::Path, wait: std::time::Duration) -> Capture {
    let start = Instant::now();
    while start.elapsed() < wait {
        let found = std::fs::read_dir(dir.join("captures"))
            .into_iter()
            .flatten();
        let mut found = found.map(|e| e.unwrap().path());
        // A `.partial` file is renamed when its write ends, so only a
        // finished capture is read.
        let failure = |p: &PathBuf| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.starts_with("f-") && name.ends_with(".json")
        };
        if let Some(path) = found.find(failure) {
            return opened(&wait_for_file(&path));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no failure capture in {}", dir.display());
}

fn prefix_ids(capture: &Capture) -> Vec<&str> {
    capture.prefix.iter().map(|op| op.id.as_str()).collect()
}

/// An outside trial: the order that took the last unit ended after the
/// failing order, so the prefix missed it and seeded replay gave a false
/// `fixed`. An operation open at the target's end now joins the prefix.
#[test]
fn a_capture_waits_for_the_operations_that_overlapped_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = started(dir.path());
    recorder.waits.store(true, Ordering::Relaxed);
    let input = http_input("POST", "/orders", json!({}));
    recorder.begin(id("other"), "POST /orders".into(), None, input);
    assert!(run(&recorder, "target", 500, None).is_none(), "it waits");
    // This one starts after the target ended: it does not belong.
    run(&recorder, "later", 201, None);
    recorder.end(&id("other"), Outcome::new(201, vec![], Body::Empty, None));
    let capture = failure_capture(dir.path(), std::time::Duration::from_secs(3));
    assert_eq!(prefix_ids(&capture), ["other"]);
    let (other, target) = (
        capture.prefix[0].span.unwrap(),
        capture.target.span.unwrap(),
    );
    assert!(other.start_us <= target.start_us && other.end_us > target.end_us);
}

#[test]
fn the_wait_ends_at_its_limit_and_at_shutdown() {
    let now = Instant::now();
    let pending = || State {
        pending: vec![Pending {
            startup: operation("startup"),
            ring: Ring::default(),
            target: operation("target"),
            incomplete: None,
            waiting: HashSet::from([id("other")]),
            deadline: now + CAPTURE_WAIT,
        }],
        ..State::default()
    };
    let mut waiting = pending();
    assert!(waiting.settle(Some(&operation("x")), now).is_empty());
    assert!(waiting.settle(None, now + CAPTURE_WAIT / 2).is_empty());
    let just_before = now + CAPTURE_WAIT.saturating_sub(std::time::Duration::from_micros(1));
    let due = waiting.settle(Some(&operation("other")), just_before);
    assert_eq!((due.len(), due[0].ring.ops.len()), (1, 1));
    assert!(waiting.pending.is_empty());
    let beyond = now + CAPTURE_WAIT + std::time::Duration::from_millis(1);
    for late in [now + CAPTURE_WAIT, beyond] {
        let due = pending().settle(Some(&operation("other")), late);
        assert_eq!((due.len(), due[0].ring.ops.len()), (1, 0), "{late:?}");
    }
    // Shutdown assembles a capture that still waits.
    let dir = tempfile::tempdir().unwrap();
    let recorder = started(dir.path());
    recorder.waits.store(true, Ordering::Relaxed);
    let input = http_input("POST", "/orders", json!({}));
    recorder.begin(id("other"), "POST /orders".into(), None, input);
    assert!(run(&recorder, "target", 500, None).is_none());
    recorder.settle_captures(true);
    let capture = failure_capture(dir.path(), std::time::Duration::from_secs(3));
    assert_eq!(capture.prefix.len(), 0);
}

/// No other operation ends: the capture thread ends the wait by time.
#[test]
fn a_waiting_capture_is_assembled_without_more_traffic() {
    let dir = tempfile::tempdir().unwrap();
    let recorder: &'static Recorder = Box::leak(Box::new(started(dir.path())));
    recorder.watch_captures();
    let input = http_input("POST", "/orders", json!({}));
    recorder.begin(id("other"), "POST /orders".into(), None, input);
    assert!(run(recorder, "target", 500, None).is_none());
    let ended = Instant::now();
    let capture = failure_capture(dir.path(), CAPTURE_WAIT * 3);
    let waited = ended.elapsed();
    assert!(
        waited + std::time::Duration::from_millis(50) >= CAPTURE_WAIT,
        "{waited:?}"
    );
    assert!(capture.prefix.is_empty(), "the open operation stays out");
}

#[test]
fn effects_above_limit_mark_operation_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = recorder(dir.path());
    recorder.begin(id("h1"), "x".into(), None, Input::Task {});
    for _ in 0..=EFFECTS_PER_OPERATION {
        recorder.effect(
            &id("h1"),
            Call::Clock {
                source: "wall".into(),
            },
            json!(1),
        );
    }
    let state = recorder.state.lock().unwrap();
    let open = &state.open[&id("h1")];
    assert_eq!(open.effects.len(), EFFECTS_PER_OPERATION);
    assert!(open.incomplete.is_some());
}

/// A recorder with a journal in `dir/journal` and its spool there.
fn journaled(dir: &std::path::Path, store: Store) -> Recorder {
    let mut recorder = recorder(dir);
    recorder.uploader = Uploader::start(
        store,
        dir.join("journal/spool"),
        SPOOL_RETRY,
        false,
        Some(keys().0.clone()),
    );
    let meta = journal::Meta {
        revision: "abcdef0".into(),
        runtime: "test".into(),
        sdk_version: "0".into(),
        pid: 1,
        started_at_ms: 1,
        memory_limit_bytes: None,
        os: None,
    };
    let key = JournalKey::random().unwrap();
    let journal = Journal::create(&dir.join("journal"), &meta, 32 << 20, &key, None).unwrap();
    recorder.journal = OnceLock::from(journal);
    recorder.journal_spec = Some((dir.join("journal"), meta, 32 << 20, key));
    recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
    recorder.end(&id("startup"), Outcome::new(200, vec![], Body::Empty, None));
    recorder
}

fn files(dir: &std::path::Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    entries
        .flat_map(|path| {
            if path.is_dir() {
                files(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// Only the app user can read the file (decision 48): mode 0600 in a
/// 0700 directory, or one ACL entry on Windows.
fn assert_private(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(path) & 0o777, 0o600, "{}", path.display());
        assert_eq!(
            mode(path.parent().unwrap()) & 0o777,
            0o700,
            "{}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let entries = text.lines().filter(|line| line.contains(":(")).count();
        assert_eq!(entries, 1, "{text}");
        assert!(text.contains(":(F)") && !text.contains("(I)"), "{text}");
    }
}

#[test]
fn the_journal_and_the_spool_hold_no_secret_and_crash_masks_still_match() {
    let dir = tempfile::tempdir().unwrap();
    // A store that is a file: every upload fails, so captures go to the spool.
    std::fs::write(dir.path().join("store"), b"").unwrap();
    let recorder = journaled(dir.path(), Store::Local(dir.path().join("store")));
    let (token, email, password) = ("tok-auth-9f8e7d", "alice@corp.io", "env-pw-5ecret");
    let mut input = http_input("POST", "/login", json!({"email": email}));
    if let Input::Http { headers, .. } = &mut input {
        headers.push(("authorization".into(), format!("Bearer {token}")));
    }
    let sql = "SELECT id FROM users WHERE email = $1 AND key = $2";
    // h1 fails, and its capture goes to the spool. h2 is open: a crash.
    for op in ["h1", "h2"] {
        recorder.begin(id(op), "POST /login".into(), None, input.clone());
        let env = Call::Env {
            name: "DB_KEY".into(),
        };
        recorder.effect(&id(op), env, json!({"ok": {"value": password}}));
        let params = vec![json!(email), json!(password)];
        let query = Call::Database {
            system: System::Postgres,
            sql: sql.into(),
            params,
        };
        recorder.effect(&id(op), query, json!({"ok": {"rows": []}}));
        let (input_digest, key_digest) = (digest(token.as_bytes()), digest(password.as_bytes()));
        let op_name = "jwt_verify".into();
        let crypto = Call::Crypto {
            op: op_name,
            input_digest,
            key_digest,
        };
        recorder.effect(&id(op), crypto, json!({"ok": true}));
    }
    recorder.end(&id("h1"), Outcome::new(500, vec![], Body::Empty, None));
    recorder.uploader().drain(std::time::Duration::ZERO);
    let spooled = || recorder.uploader().spooled() == 1;
    for _ in 0..500 {
        if spooled() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let written = files(&dir.path().join("journal"));
    assert_eq!(
        written.len(),
        2,
        "the journal and one spool file: {written:?}"
    );
    let key = &recorder.journal_spec.as_ref().unwrap().3;
    for path in &written {
        assert_private(path);
        let bytes = journal_bytes(path);
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if path.extension().unwrap() == "journal" {
            assert!(!text.contains("POST /login"), "the journal is sealed");
            text = journal::record_texts(&bytes, key).unwrap().concat();
            assert!(text.contains("POST /login"), "{text}");
        }
        let digests = [digest(token.as_bytes()), digest(password.as_bytes())];
        for secret in [token, email, password, &digests[0], &digests[1]] {
            assert!(!text.contains(secret), "{secret} in {}", path.display());
        }
    }
    let journal = written
        .iter()
        .find(|p| p.extension().unwrap() == "journal")
        .unwrap();
    assert_crash_replays(&recorder, journal, sql);
}

/// A crash capture from the journal, redacted again: the app in replay
/// gets the masks and makes calls with the recorded keys.
fn assert_crash_replays(recorder: &Recorder, journal: &std::path::Path, sql: &str) {
    let token = "tok-auth-9f8e7d";
    let key = &recorder.journal_spec.as_ref().unwrap().3;
    let recovered = journal::read(&journal_bytes(journal), Some(key)).unwrap();
    let crash = crate::test_support::crash_captures(
        recovered,
        reproit_record::CrashSource::Crashed,
        None,
        None,
        recorder,
    )
    .pop()
    .unwrap();
    let capture = recorder.redactor.redact(crash);
    let Input::Http { headers, body, .. } = &capture.target.input else {
        panic!("http")
    };
    let auth = headers.iter().find(|(name, _)| name == "authorization");
    let masked_token = auth.unwrap().1.strip_prefix("Bearer ").unwrap().to_owned();
    let masked_email = body
        .to_bytes()
        .map(|b| serde_json::from_slice::<Value>(&b).unwrap());
    let masked_email = masked_email.unwrap()["email"].clone();
    let effects = &capture.target.effects;
    let masked_key = effects[0].result()["ok"]["value"].clone();
    let replayed = [
        Call::Database {
            system: System::Postgres,
            sql: sql.into(),
            params: vec![masked_email, masked_key.clone()],
        },
        Call::Crypto {
            op: "jwt_verify".into(),
            input_digest: crate::redact::crypto_digest(masked_token.as_bytes()),
            key_digest: crate::redact::crypto_digest(masked_key.as_str().unwrap().as_bytes()),
        },
    ];
    for (effect, call) in effects[1..].iter().zip(replayed) {
        assert_eq!(
            effect.call_key,
            call.key(),
            "{:?} against {call:?}",
            effect.call
        );
    }
    assert_eq!(masked_token, recorder.redactor.mask(token));
}

fn journal_bytes(path: &std::path::Path) -> Vec<u8> {
    let file = std::fs::File::open(path).unwrap();
    crate::memory::map_read(&file).unwrap().to_vec()
}

#[test]
fn a_clean_end_deletes_the_journal_only_when_nothing_is_left() {
    let journal_files = |dir: &std::path::Path| {
        let all = files(&dir.join("journal"));
        all.iter()
            .filter(|p| p.extension().unwrap() == "journal")
            .count()
    };
    let finish = |open: bool, spooled: bool, keep: bool| {
        let dir = tempfile::tempdir().unwrap();
        if spooled {
            // A store that is a file: the spool retry cannot deliver the
            // capture before the end, so it stays in the spool.
            std::fs::write(dir.path().join("sink"), b"").unwrap();
        }
        let recorder = journaled(dir.path(), Store::Local(dir.path().join("sink")));
        recorder.begin(id("h1"), "GET /x".into(), None, Input::Task {});
        if !open {
            recorder.end(&id("h1"), Outcome::new(200, vec![], Body::Empty, None));
        }
        if spooled {
            // Written and renamed, as the spool writes: the spool retry deletes
            // a capture file that it reads before its key line is there.
            let spool = dir.path().join("journal/spool");
            std::fs::create_dir_all(&spool).unwrap();
            std::fs::write(spool.join("1-1-1.tmp"), b"k\n{}").unwrap();
            std::fs::rename(spool.join("1-1-1.tmp"), spool.join("1-1-1.capture")).unwrap();
        }
        recorder.finish_clean(keep);
        journal_files(dir.path())
    };
    assert_eq!(
        finish(false, false, false),
        0,
        "a clean end with nothing left"
    );
    assert_eq!(finish(true, false, false), 1, "an unfinished operation");
    assert_eq!(finish(false, true, false), 1, "a capture in the spool");
    assert_eq!(finish(false, false, true), 1, "the SDK keeps it");
}

/// The replayability of a capture of one HTTP operation.
fn http_replayability(
    request: &[(&str, &str)],
    status: u16,
    response: &[(&str, &str)],
) -> Replayability {
    let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| ((*n).into(), (*v).into()))
            .collect()
    };
    let mut target = operation("h1");
    target.input = Input::Http {
        method: "GET".into(),
        path: "/events".into(),
        headers: pairs(request),
        body: Body::Empty,
    };
    target.outcome = Outcome::new(status, pairs(response), Body::Empty, None);
    let settings = RecordSettings {
        revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
        runtime: "test".into(),
        sdk_version: "0".into(),
        fault: None,
    };
    let id = |_| CaptureId::try_from("s-1-1".to_owned()).ok();
    let parts = (operation("startup"), vec![], target, None);
    let capture = assemble_capture(&settings, id, parts);
    capture.unwrap().replayability
}

fn unsupported_reason(replayability: Replayability) -> String {
    match replayability {
        Replayability::Unsupported { reason } => reason,
        other => panic!("expected unsupported, got {other:?}"),
    }
}

#[test]
fn a_websocket_upgrade_request_is_unsupported() {
    let request = [("Connection", "Upgrade"), ("UPGRADE", "WebSocket")];
    let reason = unsupported_reason(http_replayability(&request, 400, &[]));
    assert!(reason.contains("WebSocket upgrade"), "{reason}");
}

#[test]
fn a_switching_protocols_response_is_unsupported() {
    let reason = unsupported_reason(http_replayability(&[], 101, &[("upgrade", "websocket")]));
    assert!(reason.contains("WebSocket upgrade"), "{reason}");
}

#[test]
fn an_event_stream_response_is_unsupported() {
    for content_type in ["text/event-stream", "Text/Event-Stream; charset=utf-8"] {
        let response = [("Content-Type", content_type)];
        let reason = unsupported_reason(http_replayability(&[], 200, &response));
        assert!(reason.contains("server-sent event stream"), "{reason}");
    }
}

#[test]
fn a_json_response_stays_replayable() {
    let request = [("accept", "text/event-stream"), ("upgrade", "h2c")];
    let response = [("content-type", "application/json; charset=utf-8")];
    let replayability = http_replayability(&request, 200, &response);
    assert_eq!(replayability, Replayability::Complete);
}

/// Decision 306: an operation at the effect limit is cut, and only past its
/// cut is the capture incomplete. A body that replay cannot send makes the
/// whole capture incomplete.
#[test]
fn an_operation_at_the_effect_limit_is_cut() {
    let clock = Call::Clock {
        source: "wall".into(),
    };
    let full = |op: &str| {
        let mut operation = operation(op);
        operation.input = http_input("POST", "/x", Value::Null);
        let effects = (0..EFFECTS_PER_OPERATION).map(|n| (clock.clone(), json!({"ok": n})));
        let effects = effects
            .enumerate()
            .map(|(seq, (call, result))| Effect::new(u32::try_from(seq).unwrap(), call, result));
        operation.effects = effects.collect();
        operation
    };
    let settings = RecordSettings {
        revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
        runtime: "test".into(),
        sdk_version: "0".into(),
        fault: None,
    };
    let assemble = |earlier, target, incomplete| {
        let id = |_| CaptureId::try_from("s-1-1".to_owned()).ok();
        let parts = (operation("startup"), earlier, target, incomplete);
        assemble_capture(&settings, id, parts)
            .unwrap()
            .replayability
    };
    let mut target = full("h1");
    target.outcome = Outcome::new(500, vec![], Body::Empty, None);
    let cut = assemble(vec![], target.clone(), Some(effects_reason()));
    assert_eq!(cut.cut(), [id("h1")], "the writer's reason is the cut");
    let reason = "more than 1024 effects";
    assert!(matches!(&cut, Replayability::Incomplete { reason: r, .. } if r == reason));
    let earlier = assemble(vec![full("h0")], operation("h1"), None);
    assert_eq!(earlier.cut(), [id("h0")], "a prefix operation is cut too");
    let not_sampled = Some(crate::sample::NOT_SAMPLED.to_owned());
    let whole = assemble(vec![], target.clone(), not_sampled);
    assert!(whole.cut().is_empty(), "another limit is whole: {whole:?}");
    target.input = Input::Http {
        method: "POST".into(),
        path: "/x".into(),
        headers: vec![],
        body: Body::capture(&vec![b'a'; BODY_BYTES + 1], None, BODY_BYTES),
    };
    let body = assemble(vec![], target, Some(effects_reason()));
    let Replayability::Incomplete { reason, cut } = body else {
        panic!("a digest-only body is incomplete");
    };
    assert!(
        cut.is_empty() && reason.contains("request body"),
        "{reason}"
    );
}
