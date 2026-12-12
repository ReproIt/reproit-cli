use reproit_record::ErrorIdentity;
use serde_json::{Value, json};

use super::*;
use crate::test_support::{capture_with, http_input};

fn replayed(outcome: Outcome) -> ReplayEnd {
    let handled = outcome.status != 404;
    ReplayEnd::Outcome {
        outcome,
        handled,
        peak_memory_bytes: None,
    }
}

fn outcome(status: u16, body: Value) -> Outcome {
    Outcome::new(status, vec![], Body::Json { value: body }, None)
}

fn failure(capture_status: u16, error: Option<&str>) -> Capture {
    let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
    let identity = error.map(|frame| ErrorIdentity {
        error_type: "panic".into(),
        frame: frame.into(),
        route: "GET /x".into(),
        function: String::new(),
        message: "boom".into(),
    });
    capture.target.outcome = Outcome::new(capture_status, vec![], Body::Empty, identity);
    capture.expected = capture.target.outcome.clone();
    capture.label = Label::Failure;
    capture
}

/// The recorded error of `capture` with another type.
fn recorded_error(capture: &Capture, error_type: &str) -> Option<ErrorIdentity> {
    let mut error = capture.target.outcome.error.clone()?;
    error.error_type = error_type.into();
    Some(error)
}

fn verdict(capture: &Capture, actual: Outcome, ignore: &[IgnoreRule]) -> Verdict {
    compare(capture, &replayed(actual), ignore).verdict
}

fn crashed(kind: CrashKind, limit: Option<u64>) -> Capture {
    let mut capture = failure(500, Some("src/a.rs:1"));
    capture.crash = Some(Crash {
        source: reproit_record::CrashSource::Crashed,
        kind,
        memory_limit_bytes: limit,
        peak_memory_bytes: None,
    });
    capture
}

fn signal(name: &str) -> CrashKind {
    CrashKind::Signal { name: name.into() }
}

#[test]
fn crash_verdicts() {
    let exited = |kind: CrashKind| ReplayEnd::Exited {
        kind,
        detail: String::new(),
    };
    let segv = crashed(signal("SIGSEGV"), None);
    let still = compare(&segv, &exited(signal("SIGSEGV")), &[]).verdict;
    assert_eq!(still, Verdict::StillFails);
    let other = compare(&segv, &exited(signal("SIGABRT")), &[]).verdict;
    assert_eq!(other, Verdict::DifferentFailure);
    assert_eq!(verdict(&segv, outcome(200, json!({})), &[]), Verdict::Fixed);
    let unknown = crashed(CrashKind::Unknown, None);
    let any = compare(&unknown, &exited(CrashKind::ExitCode { code: 1 }), &[]).verdict;
    assert_eq!(any, Verdict::StillFails);
    // Out of memory: the replayed peak at the limit fails, one byte below does not.
    let oom = crashed(CrashKind::OutOfMemory, Some(1000));
    let peak = |bytes: u64| ReplayEnd::Outcome {
        outcome: outcome(200, json!({})),
        handled: true,
        peak_memory_bytes: Some(bytes),
    };
    assert_eq!(compare(&oom, &peak(1000), &[]).verdict, Verdict::StillFails);
    assert_eq!(compare(&oom, &peak(999), &[]).verdict, Verdict::Fixed);
    let killed = compare(&oom, &exited(signal("SIGKILL")), &[]).verdict;
    assert_eq!(killed, Verdict::StillFails);
    // Regression: Windows ends a replay at the limit with the out-of-memory
    // status, not SIGKILL (decision 291).
    let windows = compare(&oom, &exited(CrashKind::OutOfMemory), &[]).verdict;
    assert_eq!(windows, Verdict::StillFails);
    let other = compare(&oom, &exited(signal("SIGTERM")), &[]).verdict;
    assert_eq!(other, Verdict::DifferentFailure);
    // A capture with no crash treats an ended app as before.
    let plain = failure(500, Some("src/a.rs:1"));
    let ended = compare(&plain, &exited(signal("SIGSEGV")), &[]).verdict;
    assert_eq!(ended, Verdict::DifferentFailure);
    // Replay reached the point where the recording ends (decision 279).
    let at = ReplayEnd::AtCrash("the recording ends before x".into());
    assert_eq!(compare(&segv, &at, &[]).verdict, Verdict::StillFails);
    assert_eq!(compare(&plain, &at, &[]).verdict, Verdict::DifferentFailure);
}

#[test]
fn failure_verdicts() {
    let capture = failure(500, Some("src/a.rs:1"));
    let same = Outcome::new(
        500,
        vec![],
        Body::Empty,
        capture.target.outcome.error.clone(),
    );
    assert_eq!(verdict(&capture, same, &[]), Verdict::StillFails);
    let mut other_error = capture.target.outcome.error.clone().unwrap();
    other_error.frame = "src/b.rs:9".into();
    let other = Outcome::new(500, vec![], Body::Empty, Some(other_error));
    assert_eq!(verdict(&capture, other, &[]), Verdict::DifferentFailure);
    assert_eq!(
        verdict(&capture, outcome(200, json!({})), &[]),
        Verdict::Fixed
    );
    assert_eq!(
        verdict(&capture, outcome(404, json!({})), &[]),
        Verdict::Stale
    );
}

#[test]
fn kept_fixed_failure_is_a_positive_check() {
    let mut capture = failure(500, None);
    (capture.expected, capture.expect) = (outcome(200, json!({"open": 0})), Expect::Kept);
    assert_eq!(
        verdict(&capture, outcome(200, json!({"open": 0})), &[]),
        Verdict::Fixed
    );
    assert_eq!(
        verdict(&capture, outcome(200, json!({"open": 1})), &[]),
        Verdict::Changed
    );
    assert_eq!(
        verdict(&capture, outcome(500, json!({})), &[]),
        Verdict::StillFails
    );
}

#[test]
fn success_verdicts_use_ignore_rules() {
    let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
    capture.expected = outcome(200, json!({"a": 1, "updated_at": "t1"}));
    capture.target.outcome = capture.expected.clone();
    let ignore = [IgnoreRule::try_from("$.updated_at".to_owned()).unwrap()];
    let later = outcome(200, json!({"a": 1, "updated_at": "t2"}));
    assert_eq!(verdict(&capture, later.clone(), &ignore), Verdict::Same);
    let result = compare(&capture, &replayed(later), &[]);
    assert_eq!(result.verdict, Verdict::Changed);
    assert!(result.detail.contains("$.updated_at"), "{}", result.detail);
    assert_eq!(
        verdict(&capture, outcome(400, json!({})), &[]),
        Verdict::Stale
    );
}

#[test]
fn divergence_and_replayability_take_precedence() {
    let mut capture = failure(500, None);
    let diverged = compare(
        &capture,
        &ReplayEnd::Diverged(Divergence::text("database SELECT 2")),
        &[],
    );
    assert_eq!(diverged.verdict, Verdict::Diverged);
    capture.replayability = Replayability::Incomplete {
        reason: "body".into(),
        cut: vec![],
    };
    assert_eq!(
        verdict(&capture, outcome(200, json!({})), &[]),
        Verdict::Incomplete
    );
}

/// `port --answer` fills the first call replay stopped at: a prefix
/// operation runs before the target.
#[test]
fn the_first_unrecorded_call_is_where_replay_stopped() {
    let at = |id: &str, name: &str| Divergence {
        reason: format!("env {name}"),
        unrecorded: Some(Unrecorded {
            operation: reproit_record::OperationId::try_from(id.to_owned()).unwrap(),
            call: reproit_record::Call::Env { name: name.into() },
            unread: None,
            found: None,
        }),
    };
    let target = ReplayEnd::Diverged(at("h1", "TARGET"));
    let prefix = ReplayEnd::AfterPrefixDivergence {
        prefix: vec![Divergence::text("no call"), at("h0", "PREFIX")],
        end: Box::new(target.clone()),
    };
    let name = |end: &ReplayEnd| end.unrecorded().map(|u| u.call.summary());
    assert_eq!(name(&target).as_deref(), Some("env TARGET"));
    assert_eq!(name(&prefix).as_deref(), Some("env PREFIX"));
    // The target's call decided the `diverged`, so the output names it.
    let deciding = prefix.deciding().map(|u| u.call.summary());
    assert_eq!(deciding.as_deref(), Some("env TARGET"));
    let crashed = ReplayEnd::Crashed("exit".into());
    assert!(crashed.unrecorded().is_none());
    assert!(
        ReplayEnd::Diverged(Divergence::text("startup diverged"))
            .unrecorded()
            .is_none()
    );
}

/// Regression: a changed query in an earlier route made every later
/// target `diverged` (step 12 trial). Now only verdicts that the ended
/// operation cannot fake stand.
#[test]
fn a_prefix_divergence_keeps_only_verdicts_it_cannot_fake() {
    let after = |end: ReplayEnd| ReplayEnd::AfterPrefixDivergence {
        prefix: vec![Divergence::text("h3 (POST /orders): database update")],
        end: Box::new(end),
    };
    let failing = failure(500, Some("src/a.rs:1"));
    let same_failure = Outcome::new(500, vec![], Body::Empty, failing.expected.error.clone());
    let still = compare(&failing, &after(replayed(same_failure)), &[]);
    assert_eq!(still.verdict, Verdict::StillFails);
    assert!(still.detail.contains("POST /orders"), "{}", still.detail);
    let fixed = compare(&failing, &after(replayed(outcome(200, json!({})))), &[]);
    // The proof step reads a `fixed` (decision 280).
    assert_eq!(fixed.verdict, Verdict::Fixed);
    assert!(fixed.detail.contains("POST /orders"), "{}", fixed.detail);
    let mut success = failure(200, None);
    success.label = Label::Success;
    success.expected = outcome(200, json!({"n": 1}));
    let same = compare(
        &success,
        &after(replayed(outcome(200, json!({"n": 1})))),
        &[],
    );
    assert_eq!(same.verdict, Verdict::Same);
    let changed = compare(
        &success,
        &after(replayed(outcome(200, json!({"n": 2})))),
        &[],
    );
    assert_eq!(changed.verdict, Verdict::Diverged);
    let target_diverged = after(ReplayEnd::Diverged(Divergence::text("cache GET k")));
    assert_eq!(
        compare(&success, &target_diverged, &[]).detail,
        "cache GET k"
    );
    // A kept fixed check holds the outcome of the proven fix: the same
    // outcome stands as `same` does (decision 254). Another does not.
    let mut kept = failing.clone();
    (kept.expected, kept.expect) = (outcome(200, json!({"n": 1})), Expect::Kept);
    let held = compare(&kept, &after(replayed(outcome(200, json!({"n": 1})))), &[]);
    assert_eq!(held.verdict, Verdict::Fixed, "{}", held.detail);
    assert!(held.detail.contains("POST /orders"), "{}", held.detail);
    let other = compare(&kept, &after(replayed(outcome(200, json!({"n": 2})))), &[]);
    assert_eq!(other.verdict, Verdict::Diverged);
}

/// Decision 269: a check kept with `--expect-failure` passes only while
/// replay gives the pinned failure. The recorded failure still fails,
/// and any other end changes the verdict.
#[test]
fn a_pinned_failure_is_fixed_only_while_it_holds() {
    let unavailable = Outcome::new(503, vec![], Body::Empty, None);
    let mut pinned = failure(500, Some("src/a.rs:1"));
    assert_eq!(stated(&pinned), None);
    (pinned.expected, pinned.expect) = (unavailable.clone(), Expect::Kept);
    assert_eq!(stated(&pinned).as_deref(), Some("failure: status 503"));
    assert_eq!(failure_text(&unavailable), "status 503");
    let mut named = unavailable.clone();
    named.error = recorded_error(&pinned, "http_503");
    assert_eq!(failure_text(&named), "status 503");
    let held = compare(&pinned, &replayed(unavailable.clone()), &[]);
    assert_eq!(held.verdict, Verdict::Fixed);
    assert_eq!(held.detail, "expected failure: status 503");
    let recorded = pinned.target.outcome.clone();
    assert_eq!(verdict(&pinned, recorded.clone(), &[]), Verdict::StillFails);
    let gateway = Outcome::new(502, vec![], Body::Empty, None);
    assert_eq!(verdict(&pinned, gateway, &[]), Verdict::DifferentFailure);
    let mut logged = recorded.clone();
    let error = logged.error.as_mut().unwrap();
    (logged.status, error.error_type) = (503, "error_log".into());
    assert_eq!(verdict(&pinned, logged, &[]), Verdict::DifferentFailure);
    let ok = compare(&pinned, &replayed(outcome(200, json!({}))), &[]);
    assert_eq!(ok.verdict, Verdict::Changed, "{}", ok.detail);
    // An error log pins its identity, and a crash still fails as the crash.
    let mut identity = pinned.clone();
    identity.expected = Outcome::new(503, vec![], Body::Empty, recorded.error.clone());
    identity.expected.error.as_mut().unwrap().frame = "src/b.rs:9".into();
    assert_eq!(failure_text(&identity.expected), "status 503: panic");
    let same_place = Outcome::new(503, vec![], Body::Empty, identity.expected.error.clone());
    assert_eq!(verdict(&identity, same_place, &[]), Verdict::Fixed);
    assert_eq!(
        verdict(&identity, unavailable.clone(), &[]),
        Verdict::DifferentFailure
    );
    let mut crash = crashed(signal("SIGKILL"), None);
    (crash.expected, crash.expect) = (unavailable.clone(), Expect::Kept);
    let killed = ReplayEnd::Exited {
        kind: signal("SIGKILL"),
        detail: String::new(),
    };
    assert_eq!(compare(&crash, &killed, &[]).verdict, Verdict::StillFails);
    assert_eq!(verdict(&crash, unavailable.clone(), &[]), Verdict::Fixed);
    // The pinned outcome stands after ended prefix operations, as a kept
    // fixed outcome does.
    let after = ReplayEnd::AfterPrefixDivergence {
        prefix: vec![Divergence::text("h3 (POST /orders): database update")],
        end: Box::new(replayed(unavailable)),
    };
    assert_eq!(compare(&pinned, &after, &[]).verdict, Verdict::Fixed);
}

/// Decision 281 (trial 30c): a success that recorded a wrong 404 is kept
/// with `--expect 200`. The 404 is the bug, so it still fails, and only
/// the stated status is fixed. It needs a proof as a failure does.
#[test]
fn a_stated_status_fails_until_replay_gives_it() {
    let mut wrong = failure(404, None);
    wrong.label = Label::Success;
    assert!(!recorded_failure(&wrong));
    let recorded = wrong.target.outcome.clone();
    assert_eq!(verdict(&wrong, recorded, &[]), Verdict::Same);
    wrong.expect = Expect::Status { status: 200 };
    assert!(recorded_failure(&wrong));
    assert_eq!(stated(&wrong).as_deref(), Some("status 200"));
    let gives = |status| verdict(&wrong, outcome(status, json!({})), &[]);
    assert_eq!(gives(404), Verdict::StillFails);
    assert_eq!(gives(200), Verdict::Fixed);
    assert_eq!(gives(400), Verdict::Changed);
    assert_eq!(gives(500), Verdict::DifferentFailure);
}

/// Trial 33 (decision 305): a wrong 200 with an error log. The fix answers
/// 503 and keeps the log on purpose. A stated outcome decides a kept check
/// before the identity of the recorded failure does.
#[test]
fn a_stated_outcome_with_the_recorded_error_log_passes() {
    let mut wrong = failure(200, Some("server.js:62"));
    let error = wrong.target.outcome.error.clone();
    // Replay gives the recorded error log of each capture.
    let gives = |capture: &Capture, status| {
        let error = capture.target.outcome.error.clone();
        let actual = Outcome::new(status, vec![], Body::Empty, error);
        verdict(capture, actual, &[])
    };
    assert_eq!(gives(&wrong, 503), Verdict::StillFails, "no stated outcome");
    wrong.expect = Expect::Status { status: 503 };
    assert_eq!(gives(&wrong, 503), Verdict::Fixed);
    assert_eq!(gives(&wrong, 200), Verdict::StillFails, "the revert");
    // What `keep` stores after that `fixed`.
    wrong.expected = Outcome::new(503, vec![], Body::Empty, error);
    wrong.expect = Expect::Kept;
    assert_eq!(gives(&wrong, 503), Verdict::Fixed);
    assert_eq!(gives(&wrong, 200), Verdict::StillFails, "the revert");
    // A 201 with an error log that the team states is correct.
    let mut welcome = failure(201, Some("server.js:44"));
    welcome.expect = Expect::Status { status: 201 };
    assert_eq!(gives(&welcome, 201), Verdict::Same);
    // The same error log with another status is the recorded failure.
    assert_eq!(gives(&welcome, 500), Verdict::StillFails);
    welcome.expect = Expect::Kept;
    assert_eq!(gives(&welcome, 201), Verdict::Same);
    // A kept success holds no failure, so the recorded error log fails it.
    let mut fixed = failure(200, Some("server.js:70"));
    fixed.expected = Outcome::new(200, vec![], Body::Empty, None);
    fixed.expect = Expect::Kept;
    assert_eq!(gives(&fixed, 200), Verdict::StillFails);
}

#[test]
fn date_and_secret_headers_are_not_compared() {
    let with = |date: &str, cookie: &str| {
        Outcome::new(
            200,
            vec![
                ("Date".into(), date.into()),
                ("set-cookie".into(), cookie.into()),
            ],
            Body::Empty,
            None,
        )
    };
    assert!(compared(&with("a", "x"), &with("b", "y"), &[], None).is_ok());
    let custom = |value: &str| {
        Outcome::new(
            200,
            vec![("x-session-id".into(), value.into())],
            Body::Empty,
            None,
        )
    };
    assert!(compared(&custom("a"), &custom("b"), &[], None).is_ok());
}

/// Without the key (a kept check, decision 158), a recorded mask still
/// sees a change: another mask, or any value that redaction leaves raw,
/// differs. Only text that the app made from masks cannot be read
/// (decision 244).
#[test]
fn a_mask_without_the_key_differs_from_another_mask_or_a_raw_value() {
    let mask = "redacted-0123456789abcdef0123456789abcdef";
    let expected = outcome(200, json!({"name": mask, "n": 1}));
    let with = |name: Value| outcome(200, json!({"name": name, "n": 1}));
    assert!(compared(&expected, &with(json!(mask)), &[], None).is_ok());
    let other = "redacted-ffffffffffffffffffffffffffffffff";
    let raw = [
        json!(other),
        json!(7),
        json!(true),
        json!(null),
        json!("2026-12-07T10:30:00Z"),
        json!("123e4567-e89b-12d3-a456-426614174000"),
        json!("6f1c-new"),
    ];
    for live in raw {
        let changed = compared(&expected, &with(live.clone()), &[], None);
        assert!(changed.is_err_and(|d| d.starts_with("$.name")), "{live}");
    }
    let made = with(json!(format!("Dear {mask}")));
    assert!(compared(&expected, &made, &[], None).is_ok());
    // In JSON text, the same mask beside one that cannot be read.
    let text = |a: &str, b: &str| outcome(200, json!({"t": format!(r#"["{a}","{b}"]"#)}));
    let recorded = text(mask, mask);
    let live = text(mask, &format!("Dear {mask}"));
    assert!(compared(&recorded, &live, &[], None).is_ok());
    assert!(compared(&recorded, &text(mask, other), &[], None).is_err());
    let changed = outcome(200, json!({"name": "Dear Ann", "n": 2}));
    assert_eq!(
        compared(&expected, &changed, &[], None).unwrap_err(),
        "$.n: 1 became 2"
    );
    let missing = outcome(200, json!({"n": 1}));
    assert!(compared(&expected, &missing, &[], None).is_err());
}

/// With the deployment key that made the masks, a masked value is
/// compared again (decision 158 revisited).
#[test]
fn a_mask_from_the_same_key_compares_exactly() {
    let key = crate::redact::checked_key(&[3; 32]).ok();
    let masker = Redactor::with_key(reproit_record::config::Redact::default(), key);
    let expected = outcome(200, json!({"email": masker.mask("ann@corp.io")}));
    let same = outcome(200, json!({"email": "Ann@corp.io"}));
    assert!(compared(&expected, &same, &[], Some(&masker)).is_ok());
    let echoed = expected.clone();
    assert!(compared(&expected, &echoed, &[], Some(&masker)).is_ok());
    let other = outcome(200, json!({"email": "bo@corp.io"}));
    assert!(compared(&expected, &other, &[], Some(&masker)).is_err());
    assert!(compared(&expected, &other, &[], None).is_ok());
}

/// Regression (sdk-ts "fastify: record, then replay each capture"): the
/// app returned `now: Date.now()`, a time that passes the Luhn check.
/// The card rule stored it as a string mask, and replay of the same
/// time gave `$.now: "redacted-..." became 1796315793713`.
#[test]
fn a_masked_time_from_a_json_number_is_not_a_change() {
    const STAMP: u64 = 1_796_315_793_713;
    let key = crate::redact::checked_key(&[3; 32]).ok();
    let masker = Redactor::with_key(reproit_record::config::Redact::default(), key);
    let mask = masker.mask(&STAMP.to_string());
    let expected = outcome(200, json!({"now": mask, "text": mask}));
    let replayed = outcome(200, json!({"now": STAMP, "text": STAMP.to_string()}));
    assert!(compared(&expected, &replayed, &[], Some(&masker)).is_ok());
    assert!(compared(&expected, &replayed, &[], None).is_ok());
    // A real change of the time is found when the key is the same.
    let later = outcome(200, json!({"now": STAMP + 8, "text": STAMP.to_string()}));
    let found = compared(&expected, &later, &[], Some(&masker)).unwrap_err();
    assert!(found.starts_with("$.now: "), "{found}");
    let later_text = outcome(200, json!({"now": STAMP, "text": (STAMP + 8).to_string()}));
    let found = compared(&expected, &later_text, &[], Some(&masker)).unwrap_err();
    assert!(found.starts_with("$.text: "), "{found}");
    // A kept fixed failure compares the same way: `fixed`, not `changed`.
    let mut capture = failure(500, None);
    capture.expected = expected;
    assert_eq!(verdict(&capture, replayed, &[]), Verdict::Fixed);
}

/// Decision 306: an operation at the effect limit replays up to its cut.
/// A call past the cut is `incomplete`, a run that ends before the cut has
/// the usual verdict, and a crash target still at its cut reached the crash.
#[test]
fn a_replay_past_the_cut_is_incomplete() {
    use crate::matcher::Matcher;
    use reproit_record::limits::EFFECTS_PER_OPERATION;
    use reproit_record::{Call, Effect};
    let clock = Call::Clock {
        source: "monotonic".into(),
    };
    // As trial 33: the app draws fewer random values in replay, and the
    // call that waited at the kill started past the cut.
    let random = Call::Random {
        bytes: 8,
        api: None,
    };
    let drawn = Effect::new(0, random, json!({"ok": "00"}));
    let limit = u32::try_from(EFFECTS_PER_OPERATION).unwrap() - 1;
    let clocks = (1..limit).map(|seq| Effect::new(seq, clock.clone(), json!({"ok": seq})));
    let effects = [drawn].into_iter().chain(clocks);
    let abort = Call::Http {
        method: "POST".into(),
        url: "http://db.test/abort".into(),
        headers: vec![],
        body: Body::Empty,
    };
    let mut waited = Effect::new(limit, abort, Value::Null);
    waited.end = reproit_record::End::Missing { waited_ms: 5_000 };
    let input = http_input("POST", "/x", Value::Null);
    let mut capture = capture_with(input, effects.chain([waited]).collect(), Value::Null);
    let target = capture.target.id.clone();
    capture.replayability = Replayability::Incomplete {
        reason: "more than 1024 effects".into(),
        cut: vec![target.clone()],
    };
    let timer = Call::Timer { delay_ms: 5 };
    let mut matcher = Matcher::new(&capture);
    for _ in 1..limit {
        assert!(matcher.answer(&target, &clock).is_ok());
    }
    let stray = Call::Http {
        method: "GET".into(),
        url: "http://new.test/".into(),
        headers: vec![],
        body: Body::Empty,
    };
    assert!(
        matcher.answer(&target, &stray).is_err(),
        "a new call diverges"
    );
    assert_eq!(
        matcher.past_cut(),
        None,
        "the recording answers up to the cut"
    );
    // A clock read once more than recorded is past the cut: it has no
    // value, and then a timer neither fires nor waits.
    assert!(matcher.answer(&target, &clock).is_err());
    assert!(matcher.answer(&target, &timer).is_err());
    let summary = clock.summary();
    assert_eq!(matcher.past_cut(), Some((&target, summary.as_str())));
    let past = compare(&capture, &ReplayEnd::PastCut("past".into()), &[]);
    assert_eq!(
        (past.verdict, past.detail.as_str()),
        (Verdict::Incomplete, "past")
    );
    // A run that ends before the cut has the usual verdict.
    let before = replayed(Outcome::new(200, vec![], Body::Empty, None));
    assert_eq!(compare(&capture, &before, &[]).verdict, Verdict::Same);
    let whole = Capture {
        replayability: Replayability::Incomplete {
            reason: "body".into(),
            cut: vec![],
        },
        ..capture.clone()
    };
    assert_eq!(compare(&whole, &before, &[]).verdict, Verdict::Incomplete);
    // A crash target still at its cut reached the crash.
    capture.crash = Some(Crash {
        source: reproit_record::CrashSource::Crashed,
        kind: CrashKind::Signal {
            name: "SIGKILL".into(),
        },
        memory_limit_bytes: None,
        peak_memory_bytes: None,
    });
    let mut matcher = Matcher::new(&capture);
    for _ in 1..limit {
        assert!(matcher.answer(&target, &clock).is_ok());
    }
    assert!(matcher.answer(&target, &clock).is_err());
    assert_eq!(matcher.ended(), Some((&target, summary.as_str())));
    assert_eq!(matcher.past_cut(), None);
}

/// Decision 339: `\r\n` and `\n` are the same line end, so a Linux capture
/// replayed on Windows compares the same. Another text still differs.
#[test]
fn line_ends_compare_the_same_on_every_system() {
    let text = |text: &str| Outcome::new(200, vec![], Body::Text { text: text.into() }, None);
    let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
    capture.expected = text("a\nb\n");
    capture.target.outcome = capture.expected.clone();
    assert_eq!(verdict(&capture, text("a\r\nb\r\n"), &[]), Verdict::Same);
    assert_eq!(verdict(&capture, text("a\r\nc\r\n"), &[]), Verdict::Changed);
    capture.expected = outcome(200, json!({"log": "line 1\nline 2"}));
    let windows = outcome(200, json!({"log": "line 1\r\nline 2"}));
    assert_eq!(verdict(&capture, windows.clone(), &[]), Verdict::Same);
    // A kept fixed failure compares its outcome the same way.
    let mut kept = failure(500, Some("src/a.rs:1"));
    (kept.expected, kept.expect) = (capture.expected.clone(), Expect::Kept);
    assert_eq!(verdict(&kept, windows, &[]), Verdict::Fixed);
}

/// Decision 339: a frame from a Windows server is the same app file as the
/// replayed frame with `/`, so the failure still fails.
#[test]
fn a_windows_frame_still_fails_on_another_system() {
    let capture = failure(500, Some("src\\a.rs:1"));
    let mut error = capture.target.outcome.error.clone().unwrap();
    error.frame = "src/a.rs:4".into();
    let replayed = Outcome::new(500, vec![], Body::Empty, Some(error));
    assert_eq!(verdict(&capture, replayed, &[]), Verdict::StillFails);
}
