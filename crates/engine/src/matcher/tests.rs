use serde_json::json;

use super::*;
use crate::test_support::{capture_with, http_input};
use reproit_record::{End, System};

fn query(id: i64) -> Call {
    Call::Database {
        system: System::Postgres,
        sql: "SELECT * FROM todos WHERE id = $1".into(),
        params: vec![json!(id)],
    }
}

/// Answered rows are seed state, not a result: strict replay of the read
/// diverges, so the check goes to seeded replay (decision 178).
#[test]
fn answered_rows_are_not_served_and_an_answered_response_is() {
    let mut rows = Effect::new(0, query(3), Value::Null);
    rows.end = End::Answer {
        result: json!({"ok": {"rows": [{"id": 3}]}}),
    };
    let env = Call::Env { name: "PAY".into() };
    let mut value = Effect::new(1, env.clone(), Value::Null);
    value.end = End::Answer {
        result: json!({"ok": {"value": "x"}}),
    };
    let capture = capture_with(
        http_input("GET", "/", Value::Null),
        vec![rows, value],
        Value::Null,
    );
    let mut matcher = Matcher::new(&capture);
    let target = capture.target.id.clone();
    assert!(matcher.answer(&target, &query(3)).is_err());
    assert_eq!(matcher.answer(&target, &env).unwrap().0, 1);
}

#[test]
fn matches_by_key_then_recorded_order() {
    let effects = vec![
        Effect::new(0, query(1), json!("first")),
        Effect::new(1, query(2), json!("other")),
        Effect::new(2, query(1), json!("second")),
    ];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let mut matcher = Matcher::new(&capture);
    let target = capture.target.id.clone();
    assert_eq!(
        matcher.answer(&target, &query(1)).unwrap(),
        (0, json!("first"))
    );
    assert_eq!(
        matcher.answer(&target, &query(1)).unwrap(),
        (2, json!("second"))
    );
    assert_eq!(
        matcher.answer(&target, &query(2)).unwrap(),
        (1, json!("other"))
    );
    let error = matcher.answer(&target, &query(1)).unwrap_err();
    assert!(error.contains("SELECT * FROM todos"), "{error}");
    let unknown = OperationId::try_from("h99".to_owned()).unwrap();
    assert!(matcher.answer(&unknown, &query(1)).is_err());
}

/// Regression (step 12): pg's pool arms a 10 s idle timer inside the
/// app's operation. It took the app's recorded 300 ms timer, and the
/// app's own timer then never fired, so replay hung.
#[test]
fn a_timer_takes_only_a_recording_with_its_delay() {
    let timer = |delay_ms| Call::Timer { delay_ms };
    let effects = vec![Effect::new(
        0,
        timer(300),
        json!({ "ok": { "fired": true } }),
    )];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let mut matcher = Matcher::new(&capture);
    let target = capture.target.id.clone();
    let idle = matcher.answer(&target, &timer(10_000)).unwrap();
    assert_eq!(idle.1, json!({ "ok": { "fired": false } }));
    assert_eq!(
        matcher.answer(&target, &timer(300)).unwrap(),
        (0, json!({ "ok": { "fired": true } }))
    );
}

/// Regression (trial 9): a fix read `PAYMENTS_URL`, which the capture
/// never read. Replay answered "not present", so the app failed with
/// `different_failure` and the message did not name the new read.
#[test]
fn missing_timer_never_fires_and_missing_env_diverges() {
    let env = |name: &str| Call::Env { name: name.into() };
    let recorded = Effect::new(0, env("DATABASE_URL"), json!({ "ok": { "value": "x" } }));
    let capture = capture_with(
        http_input("GET", "/", Value::Null),
        vec![recorded],
        Value::Null,
    );
    let mut matcher = Matcher::new(&capture);
    let target = capture.target.id.clone();
    let timer = matcher
        .answer(&target, &Call::Timer { delay_ms: 5 })
        .unwrap();
    assert_eq!(timer.1, json!({ "ok": { "fired": false } }));
    let error = matcher.answer(&target, &env("PAYMENTS_URL")).unwrap_err();
    assert_eq!(error, "env PAYMENTS_URL");
    let mut seeded = Matcher::new(&capture);
    seeded.seeded = true;
    assert_eq!(
        seeded.answer(&target, &env("PAYMENTS_URL")).unwrap_err(),
        "env PAYMENTS_URL"
    );
    assert!(seeded.answer(&target, &env("DATABASE_URL")).is_ok());
}

/// Trial 21: a fix of a crash runs past the crash, and Fastify and pino
/// read the clock when the response ends. The target repeats its latest
/// clock value, or the latest of the capture. Others still diverge.
#[test]
fn a_crash_target_repeats_the_latest_clock_value() {
    let clock = |source: &str| Call::Clock {
        source: source.into(),
    };
    let effects = vec![Effect::new(0, clock("monotonic"), json!({"ok": 1}))];
    let mut capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let wall = Effect::new(0, clock("wall"), json!({"ok": 7}));
    capture.startup.effects.push(wall);
    let target = capture.target.id.clone();
    let startup = capture.startup.id.clone();
    let extra = |capture: &Capture| {
        let mut matcher = Matcher::new(capture);
        let first = matcher.answer(&target, &clock("monotonic")).map(|a| a.1);
        assert_eq!(first, Ok(json!({"ok": 1})));
        let more = matcher.answer(&target, &clock("monotonic")).map(|a| a.1);
        let wall = matcher.answer(&target, &clock("wall")).map(|a| a.1);
        let _ = matcher.answer(&startup, &clock("wall"));
        // The startup recorded no monotonic read (decision 260).
        let other = matcher.answer(&startup, &clock("monotonic")).is_err();
        (more, wall, other)
    };
    let (more, wall, _) = extra(&capture);
    assert!(more.is_err() && wall.is_err(), "not a crash: strict");
    capture.crash = Some(reproit_record::Crash {
        source: reproit_record::CrashSource::Crashed,
        kind: reproit_record::CrashKind::Unknown,
        memory_limit_bytes: None,
        peak_memory_bytes: None,
    });
    let (more, wall, startup_diverges) = extra(&capture);
    assert_eq!((more, wall), (Ok(json!({"ok": 1})), Ok(json!({"ok": 7}))));
    assert!(
        startup_diverges,
        "only the target takes a value of the capture"
    );
}

/// Trial 21 (decision 260): Fastify reads the clock and `Math.random` for
/// each route that it adds, so a fix that adds a route reads more in the
/// startup. Each draw takes its own API's recording, and a new read takes
/// the latest clock value or seeded bytes. The target still diverges.
#[test]
fn a_new_startup_read_takes_a_stand_in() {
    let random = |bytes, api: &str| Call::Random {
        bytes,
        api: Some(api.into()),
    };
    let wall = Call::Clock {
        source: "wall".into(),
    };
    let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
    capture.startup.effects = vec![
        Effect::new(0, wall.clone(), json!({"ok": 5})),
        Effect::new(
            1,
            random(8, "Math.random"),
            json!({"ok": "0101010101010101"}),
        ),
    ];
    let (startup, target) = (capture.startup.id.clone(), capture.target.id.clone());
    let replay = |capture: &Capture| {
        let mut matcher = Matcher::new(capture);
        let mut answer = |op: &OperationId, call: &Call| matcher.answer(op, call);
        let token = answer(&startup, &random(12, "crypto.getRandomValues")).unwrap();
        let recorded = answer(&startup, &random(8, "Math.random")).unwrap();
        assert_eq!(recorded, (1, json!({"ok": "0101010101010101"})));
        let new = answer(&startup, &random(8, "Math.random")).unwrap();
        let monotonic = Call::Clock {
            source: "monotonic".into(),
        };
        assert!(answer(&startup, &monotonic).is_err(), "not the wall value");
        let clocks = [answer(&startup, &wall), answer(&startup, &wall)];
        assert_eq!(
            clocks.map(|c| c.unwrap()),
            [(0, json!({"ok": 5})), (u32::MAX, json!({"ok": 5}))]
        );
        assert!(answer(&startup, &random(65_537, "crypto.randomBytes")).is_err());
        assert_eq!(
            answer(&target, &random(8, "Math.random")).unwrap_err(),
            "random 8 bytes from Math.random"
        );
        assert_eq!(answer(&target, &wall).unwrap_err(), "clock wall");
        assert_eq!(
            matcher.startup_new, 4,
            "the failed draw counts, not the target"
        );
        (token.1, new.1)
    };
    let (token, new) = replay(&capture);
    assert_eq!(token["ok"].as_str().map(str::len), Some(24));
    assert_eq!(new["ok"].as_str().map(str::len), Some(16));
    assert_eq!(
        replay(&capture),
        (token.clone(), new),
        "the same in each replay"
    );
    capture.id = reproit_record::CaptureId::try_from("s-2-other".to_owned()).unwrap();
    assert_ne!(
        replay(&capture).0,
        token,
        "another capture draws other bytes"
    );
}

#[test]
fn seeded_replay_repeats_the_latest_clock_value() {
    let clock = || Call::Clock {
        source: "monotonic".into(),
    };
    let effects = vec![
        Effect::new(0, clock(), json!({"ok": 1})),
        Effect::new(1, clock(), json!({"ok": 2})),
    ];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let mut strict = Matcher::new(&capture);
    let _ = (
        strict.answer(&target, &clock()),
        strict.answer(&target, &clock()),
    );
    assert!(strict.answer(&target, &clock()).is_err());
    let mut seeded = Matcher::new(&capture);
    seeded.seeded = true;
    let extra = seeded.answer(&target, &clock()).unwrap();
    assert_eq!(extra.1, json!({"ok": 1}));
    let _ = seeded.answer(&target, &clock());
    assert_eq!(
        seeded.answer(&target, &clock()).unwrap().1,
        json!({"ok": 2})
    );
    let wall = Call::Clock {
        source: "wall".into(),
    };
    let error = seeded.answer(&target, &wall).unwrap_err();
    assert_eq!(error, "clock wall", "no recording of that clock");
}

/// Regression (trial 9): seeded replay of a race gave `diverged: clock
/// wall`. A prefix signup failed and logged the error, which read the
/// clock, so the message must name that operation.
#[test]
fn a_divergence_names_an_operation_that_is_not_the_target() {
    let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
    let mut signup = capture.target.clone();
    signup.id = OperationId::try_from("h0".to_owned()).unwrap();
    signup.name = "POST /signup".into();
    capture.prefix.push(signup);
    capture.startup.name = "startup".into();
    let wall = Call::Clock {
        source: "wall".into(),
    };
    let (prefix, target) = (capture.prefix[0].id.clone(), capture.target.id.clone());
    let env = Call::Env {
        name: "PAYMENTS_URL".into(),
    };
    for seeded in [false, true] {
        let mut matcher = Matcher::new(&capture);
        matcher.seeded = seeded;
        let error = matcher.answer(&prefix, &wall).unwrap_err();
        assert_eq!(error, "h0 (POST /signup): clock wall");
        assert_eq!(matcher.answer(&target, &wall).unwrap_err(), "clock wall");
        let startup = matcher.answer(&OperationId::startup(), &env);
        assert_eq!(startup.unwrap_err(), "startup: env PAYMENTS_URL");
    }
}

/// Regression (trial 23): a fixed MongoDB query reached a read of
/// `ENRICH_URL` that the failed request never made. The environment
/// belongs to the process, so the value that the capture recorded in
/// another operation answers it, in strict and seeded replay. Two
/// different values answer nothing (decision 251).
#[test]
fn a_new_env_read_takes_the_value_recorded_elsewhere_in_the_process() {
    let env = |name: &str| Call::Env { name: name.into() };
    let url = json!({ "ok": { "value": "http://enrich" } });
    let mut capture = capture_with(http_input("POST", "/", Value::Null), vec![], Value::Null);
    let mut earlier = capture.target.clone();
    earlier.id = OperationId::try_from("h90".to_owned()).unwrap();
    earlier.effects = vec![Effect::new(0, env("ENRICH_URL"), url.clone())];
    capture.prefix.push(earlier.clone());
    let target = capture.target.id.clone();
    for seeded in [false, true] {
        let mut matcher = Matcher::new(&capture);
        matcher.seeded = seeded;
        let read = matcher.answer(&target, &env("ENRICH_URL")).unwrap();
        assert_eq!(read, (u32::MAX, url.clone()));
        let again = matcher.answer(&target, &env("ENRICH_URL")).unwrap();
        assert_eq!(again.1, url, "a second read takes it too");
        let other = matcher.answer(&target, &env("OTHER_URL")).unwrap_err();
        assert_eq!(other, "env OTHER_URL");
    }
    earlier.id = OperationId::try_from("h91".to_owned()).unwrap();
    let changed = json!({ "ok": { "value": "http://other" } });
    earlier.effects = vec![Effect::new(0, env("ENRICH_URL"), changed)];
    capture.prefix.push(earlier);
    let mut matcher = Matcher::new(&capture);
    let error = matcher.answer(&target, &env("ENRICH_URL")).unwrap_err();
    assert_eq!(error, "env ENRICH_URL", "two values: no answer");
}

/// Regression (the cross-system matrix): `pg` reads `USER` on Unix and
/// `USERNAME` on Windows when it loads, so a capture of one system diverged at
/// startup on the other. The read takes the value of the recorded name, masked
/// as recorded, in both directions. Another name still diverges (decision 351).
#[test]
fn an_env_read_takes_the_name_of_the_same_fact_on_the_recorded_system() {
    let env = |name: &str| Call::Env { name: name.into() };
    let mask = json!({ "ok": { "value": "env:USER:1a2b3c4d" } });
    let temp = json!({ "ok": { "value": "C:/Temp" } });
    let cases = [
        (Os::Linux, Os::Windows, "USER", "USERNAME", "USERPROFILE"),
        (Os::Macos, Os::Windows, "HOME", "USERPROFILE", "USERNAME"),
        (Os::Windows, Os::Macos, "USERNAME", "USER", "HOME"),
        (Os::Windows, Os::Linux, "TMP", "TMPDIR", "TEMPDIR"),
    ];
    for (recorded, replay, name, read, unrelated) in cases {
        let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        capture.os = Some(recorded);
        capture.startup.effects = vec![Effect::new(0, env(name), mask.clone())];
        let startup = capture.startup.id.clone();
        let mut matcher = Matcher::new(&capture);
        matcher.systems.1 = Some(replay);
        assert_eq!(
            matcher.answer(&startup, &env(read)).unwrap().1,
            mask,
            "{name} as {read}"
        );
        let other = matcher.answer(&startup, &env(unrelated)).unwrap_err();
        assert_eq!(other, format!("startup (GET /x): env {unrelated}"));
        // On the recorded system, or with no recorded system, names stay apart.
        for systems in [(Some(recorded), Some(recorded)), (None, Some(replay))] {
            matcher.systems = systems;
            let same = matcher.answer(&startup, &env(read)).unwrap_err();
            assert_eq!(same, format!("startup (GET /x): env {read}"));
        }
    }
    // The own name wins, and a Windows capture with both temp names uses TEMP first.
    let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
    capture.os = Some(Os::Windows);
    let effect = |seq, name, value: &Value| Effect::new(seq, env(name), value.clone());
    capture.startup.effects = vec![
        effect(0, "TMP", &mask),
        effect(1, "TEMP", &temp),
        effect(2, "HOME", &mask),
        effect(3, "USERPROFILE", &temp),
    ];
    let startup = capture.startup.id.clone();
    let mut matcher = Matcher::new(&capture);
    matcher.systems.1 = Some(Os::Linux);
    assert_eq!(matcher.answer(&startup, &env("TMPDIR")).unwrap().1, temp);
    assert_eq!(matcher.answer(&startup, &env("HOME")).unwrap().1, mask);
}

/// Regression (trial 23): in replay the driver drew a 16-byte session ID
/// that the recorded request had not drawn, and took the recorded 8
/// bytes of an `ObjectId`. The SDK threw an app error, which gave
/// `different_failure`, or `still_fails` when the recorded failure was
/// an error in the same function. Now replay stops (decision 251).
#[test]
fn a_random_draw_of_another_length_diverges() {
    let random = |bytes, api: &str| Call::Random {
        bytes,
        api: Some(api.into()),
    };
    let effects = vec![Effect::new(0, random(8, "ObjectId"), json!({"ok": "00"}))];
    let capture = capture_with(http_input("POST", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    for seeded in [false, true] {
        let mut matcher = Matcher::new(&capture);
        matcher.seeded = seeded;
        let error = matcher.answer(&target, &random(16, "crypto.getRandomValues"));
        let want = "random 16 bytes from crypto.getRandomValues, \
                    but the next recording is random 8 bytes from ObjectId";
        assert_eq!(error.unwrap_err(), want);
        assert_eq!(matcher.answer(&target, &random(8, "other")).unwrap().0, 0);
    }
}

#[test]
fn divergence_names_the_nearest_difference() {
    let effects = vec![Effect::new(0, query(1), json!("x"))];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let mut matcher = Matcher::new(&capture);
    let error = matcher.answer(&capture.target.id, &query(2)).unwrap_err();
    assert!(error.contains("params[0]: recorded 1, now 2"), "{error}");
    // Trial 23: a field that the recording does not have is absent, not null.
    let filter = |filter: Value| Call::Database {
        system: System::Mongodb,
        sql: "{\"op\":\"find\"}".into(),
        params: vec![json!({ "filter": filter })],
    };
    let effects = vec![Effect::new(0, filter(json!({"address": "x"})), json!("x"))];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let mut matcher = Matcher::new(&capture);
    let error = matcher
        .answer(&capture.target.id, &filter(json!({"_id": 7})))
        .unwrap_err();
    assert!(
        error.contains("filter._id: recorded absent, now 7"),
        "{error}"
    );
}

/// A positional parameter masked by its column name holds a value the
/// app made from recorded randomness. Replay sends the real value.
#[test]
fn a_masked_parameter_matches_any_string() {
    let mask = "redacted-0123456789abcdef0123456789abcdef";
    let insert = |code: Value, n: i64| Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO t (reset_code, n) VALUES ($1, $2)".into(),
        params: vec![code, json!(n)],
    };
    let effects = vec![Effect::new(0, insert(json!(mask), 1), json!("ok"))];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let mut matcher = Matcher::new(&capture);
    assert!(
        matcher.answer(&target, &insert(json!(7), 1)).is_err(),
        "a number"
    );
    assert!(
        matcher
            .answer(&target, &insert(json!("fydn42sv"), 2))
            .is_err()
    );
    let answer = matcher
        .answer(&target, &insert(json!("fydn42sv"), 1))
        .unwrap();
    assert_eq!(answer, (0, json!("ok")));
}

/// Regression: a time from the recorded clock that passes the Luhn
/// check is a card by the owner's rule, so the recording holds a string
/// mask where the app sends a number or its text. Replay sends the same
/// time again and must not diverge. Another value beside it still must.
#[test]
fn a_masked_time_matches_in_parameters_arguments_and_request_bodies() {
    const STAMP: u64 = 1_796_315_793_713;
    let mask = json!("redacted-0123456789abcdef0123456789abcdef");
    let insert = |at: Value, n: i64| Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO t (at, n) VALUES ($1, $2)".into(),
        params: vec![at, json!(n)],
    };
    let cache = |at: Value| Call::Cache {
        command: "SET".into(),
        args: vec![json!("seen"), at],
    };
    let post = |body: Value| Call::Http {
        method: "POST".into(),
        url: "http://hooks.test/log".into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: Body::Json { value: body },
    };
    let effects = vec![
        Effect::new(0, insert(mask.clone(), 1), json!({"ok": {"rows": []}})),
        Effect::new(1, cache(mask.clone()), json!({"ok": "OK"})),
        Effect::new(
            2,
            post(json!({"at": mask, "text": mask})),
            json!({"ok": {}}),
        ),
    ];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &insert(json!(STAMP), 2)).is_err());
    assert!(matcher.answer(&target, &insert(json!(true), 1)).is_err());
    assert_eq!(
        matcher.answer(&target, &insert(json!(STAMP), 1)).unwrap().0,
        0
    );
    assert_eq!(
        matcher
            .answer(&target, &cache(json!(STAMP.to_string())))
            .unwrap()
            .0,
        1
    );
    let other = post(json!({"at": STAMP, "text": STAMP.to_string(), "n": 1}));
    assert!(matcher.answer(&target, &other).is_err());
    let same = post(json!({"at": STAMP, "text": STAMP.to_string()}));
    assert_eq!(matcher.answer(&target, &same).unwrap().0, 2);
}

fn set(key: &str, text: &str) -> Call {
    let args = vec![json!(key), json!(text)];
    let command = "SET".into();
    Call::Cache { command, args }
}

/// A mask in cached JSON text matches any live value at its place: the
/// app can write a hidden value that it did not get from a masked input.
#[test]
fn a_mask_in_cached_json_text_matches_any_live_value() {
    let mask = "redacted-0123456789abcdef0123456789abcdef";
    let recorded = format!(r#"{{"id":1,"name":"{mask}"}}"#);
    let effects = vec![Effect::new(0, set("mug:1", &recorded), json!({"ok": "OK"}))];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let mut matcher = Matcher::new(&capture);
    let other_key = set("mug:2", r#"{"id":1,"name":"Mug"}"#);
    assert!(matcher.answer(&target, &other_key).is_err());
    let other_id = set("mug:1", r#"{"id":2,"name":"Mug"}"#);
    assert!(matcher.answer(&target, &other_id).is_err());
    let live = set("mug:1", r#"{"id":1,"name":"Mug"}"#);
    assert_eq!(matcher.answer(&target, &live).unwrap().0, 0);
}

/// Trial 11: seeded replay ran a changed cache write in the prefix live,
/// then stopped at a later read. The first call that left the recording
/// is the changed write, named with its operation.
#[test]
fn the_first_seeded_call_that_left_the_recording_is_named() {
    let effects = vec![
        Effect::new(0, query(1), json!({"ok": {"rows": []}})),
        Effect::new(1, set("mug:1", r#"{"name":"a"}"#), json!({"ok": "OK"})),
    ];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let live = |seq, call| SeededCall {
        operation_id: capture.target.id.clone(),
        seq,
        call,
        result: json!({"ok": "OK"}),
    };
    let same = [live(0, query(1)), live(1, set("mug:1", r#"{"name":"a"}"#))];
    assert_eq!(first_left(&capture, &same), None);
    let changed = [
        live(0, query(1)),
        live(1, set("mug:1", r#"{"name":"b"}"#)),
        live(2, query(1)),
    ];
    let left = first_left(&capture, &changed).unwrap();
    let unrecorded = left.unrecorded.unwrap();
    assert_eq!(unrecorded.call, set("mug:1", r#"{"name":"b"}"#));
    assert!(left.reason.contains("cache SET"), "{}", left.reason);
    assert!(
        left.reason.contains("nearest recording differs"),
        "{}",
        left.reason
    );
}

/// A MongoDB command holds its values as one JSON parameter. A value
/// that a field rule masked inside it matches any live string there,
/// and every other value still must match (step 15).
#[test]
fn a_mask_inside_a_mongodb_command_matches_any_live_value() {
    let find = |email: Value, limit: i64| Call::Database {
        system: System::Mongodb,
        sql: r#"{"collection":"users","db":"shop","op":"find"}"#.into(),
        params: vec![
            json!({"find": "users", "filter": {"email": {"$in": [email]}},
            "limit": limit}),
        ],
    };
    let mask = json!("redacted-0123456789abcdef0123456789abcdef");
    let effects = vec![Effect::new(0, find(mask, 1), json!({"ok": {"reply": {}}}))];
    let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let mut matcher = Matcher::new(&capture);
    let live = json!("zoe@corpmail.io");
    assert!(matcher.answer(&target, &find(live.clone(), 2)).is_err());
    let answer = matcher.answer(&target, &find(live, 1)).unwrap();
    assert_eq!(answer, (0, json!({"ok": {"reply": {}}})));
}

/// Decision 240: a call pending at the crash gets no result, and a new
/// timer of the target fires only when it ends before the crash.
#[test]
fn a_pending_call_never_answers_and_a_shorter_new_timer_fires() {
    let mut pending = Effect::new(0, query(3), Value::Null);
    pending.end = End::Missing { waited_ms: 5_000 };
    let capture = capture_with(
        http_input("GET", "/", Value::Null),
        vec![pending],
        Value::Null,
    );
    let target = capture.target.id.clone();
    let mut matcher = Matcher::new(&capture);
    let answer = matcher.answer(&target, &query(3)).unwrap();
    assert_eq!(answer, (0, json!({"pending": true})));
    let timer = |delay_ms| Call::Timer { delay_ms };
    let fired = (u32::MAX, json!({"ok": {"fired": true, "elapsed": true}}));
    let never = (u32::MAX, json!({"ok": {"fired": false}}));
    assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), fired);
    assert_eq!(matcher.answer(&target, &timer(5_000)).unwrap(), never);
    // A retry loop spends the time to the crash, then waits.
    for _ in 0..3 {
        assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), fired);
    }
    assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), never);
    let other = OperationId::startup();
    assert_eq!(matcher.answer(&other, &timer(1_000)).unwrap(), never);
}

/// Decision 266: a crash target whose recording ends before the crash.
/// Past its last recorded effect, a call that replay cannot serve ends the
/// replay as the crash. Before it, a new call still diverges.
#[test]
fn a_crash_target_ends_where_its_recording_ends() {
    let get = |url: &str| Call::Http {
        method: "GET".into(),
        url: url.into(),
        headers: vec![],
        body: Body::Empty,
    };
    let effects = vec![Effect::new(0, query(1), json!({"ok": {"rows": []}}))];
    let mut capture = capture_with(http_input("POST", "/", Value::Null), effects, Value::Null);
    let target = capture.target.id.clone();
    let (partner, insert) = (get("http://partner.test/ok"), query(2));
    let ended = |matcher: &Matcher| matcher.ended().is_some();
    // Not a crash: every new call diverges, and nothing ends.
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &query(1)).is_ok());
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(!ended(&matcher));
    capture.crash = Some(reproit_record::Crash {
        source: reproit_record::CrashSource::MemoryPressure,
        kind: reproit_record::CrashKind::OutOfMemory,
        memory_limit_bytes: Some(1 << 27),
        peak_memory_bytes: None,
    });
    // A new call before the recorded end diverges.
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(!ended(&matcher));
    assert!(matcher.answer(&target, &query(1)).is_ok());
    // Strict replay leaves a seeded call to seeded replay.
    assert!(matcher.answer(&target, &insert).is_err());
    assert!(!ended(&matcher));
    // Past the end, a call that replay cannot serve is the crash.
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(ended(&matcher));
    let at = matcher.ended();
    assert_eq!(at, Some((&target, "http GET http://partner.test/ok")));
    // A new env read is the crash too, past the end only (decision 333).
    let partner_url = Call::Env {
        name: "PARTNER_URL".into(),
    };
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &partner_url).is_err());
    assert!(!ended(&matcher));
    assert!(matcher.answer(&target, &query(1)).is_ok());
    assert!(matcher.answer(&target, &partner_url).is_err());
    assert_eq!(matcher.ended(), Some((&target, "env PARTNER_URL")));
    // Seeded replay runs the query live, which uses its recording.
    let mut matcher = Matcher::new(&capture);
    matcher.seeded = true;
    matcher.ran_live(&target, &query(3));
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(!ended(&matcher), "the recorded query is not used yet");
    matcher.ran_live(&target, &query(1));
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(ended(&matcher));
    // An answer fills in a call before the end, never one past it.
    let mut answered = Effect::new(1, partner.clone(), Value::Null);
    answered.end = End::Answer {
        result: json!({"ok": {"status": 200}}),
    };
    capture.target.effects.push(answered);
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &partner).is_ok());
    assert!(matcher.answer(&target, &query(1)).is_ok());
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &query(1)).is_ok());
    assert!(matcher.answer(&target, &partner).is_err());
    assert!(ended(&matcher));
    // A call with no end marks the crash (decision 240), so nothing ends.
    let mut pending = Effect::new(2, query(4), Value::Null);
    pending.end = End::Missing { waited_ms: 500 };
    capture.target.effects.push(pending);
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &query(1)).is_ok());
    assert!(matcher.answer(&target, &query(4)).is_ok());
    assert!(
        matcher
            .answer(&target, &get("http://partner.test/new"))
            .is_err()
    );
    assert!(!ended(&matcher));
}

/// Decision 348: the update of the Node.js test retried past the cut of
/// decision 306, and the retry at the kill had waited 300 ms. The crash came
/// 60 s after the target started, so the 2 s timer of a fix fires first.
#[test]
fn a_late_call_with_no_end_leaves_the_time_from_the_start_of_the_target() {
    let ended = (0..3).map(|seq| Effect::new(seq, query(1), json!({"ok": {"rows": []}})));
    let mut late = Effect::new(3, query(1), Value::Null);
    late.end = End::Missing { waited_ms: 300 };
    let input = http_input("POST", "/customers/1/rename", Value::Null);
    let mut capture = capture_with(input, ended.chain([late]).collect(), Value::Null);
    let target = capture.target.id.clone();
    capture.replayability = reproit_record::Replayability::Incomplete {
        reason: "more than 1024 effects".into(),
        cut: vec![target.clone()],
    };
    capture.crash = Some(reproit_record::Crash {
        source: reproit_record::CrashSource::Crashed,
        kind: reproit_record::CrashKind::Unknown,
        memory_limit_bytes: None,
        peak_memory_bytes: None,
    });
    capture.target.span = Some(reproit_record::Span {
        start_us: 250_000,
        end_us: 60_250_000,
    });
    let mut matcher = Matcher::new(&capture);
    assert!(matcher.answer(&target, &query(1)).is_ok());
    let fired = (u32::MAX, json!({"ok": {"fired": true, "elapsed": true}}));
    let timer = Call::Timer { delay_ms: 2_000 };
    assert_eq!(matcher.answer(&target, &timer).unwrap(), fired);
    let never = (u32::MAX, json!({"ok": {"fired": false}}));
    let late = Call::Timer { delay_ms: 59_000 };
    assert_eq!(matcher.answer(&target, &late).unwrap(), never);
}
