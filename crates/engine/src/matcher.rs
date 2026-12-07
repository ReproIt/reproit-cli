//! Finds the recorded result for a live call: the earliest unused effect of the
//! same operation, kind, and call key. A call with no match is a divergence:
//! replay never uses a live system.

use std::collections::{HashMap, HashSet};

use reproit_record::{Body, Call, Capture, Effect, EffectKind, Operation, OperationId};
use serde_json::{Value, json};

use crate::compare::{json_differences, shown};
use crate::redact::json_text::masked_text_matches;
use crate::redact::mask_match::{matches_mask, with_recorded_masks};
use crate::redact::{is_masked, pii};
use crate::serve::{Divergence, SeededCall, is_ordered_state_call};

pub struct Matcher {
    operations: HashMap<OperationId, Vec<Slot>>,
    /// The name of each operation other than the target, for divergences.
    names: HashMap<OperationId, String>,
    /// Seeded replay: drivers read the clock a different number of times, so
    /// an extra clock read repeats the latest recorded value in the operation.
    pub seeded: bool,
    /// The target of a crash capture and the longest wait of its pending calls.
    pending: Option<(OperationId, u64)>,
}

struct Slot {
    effect: Effect,
    used: bool,
}

impl Matcher {
    pub fn new(capture: &Capture) -> Matcher {
        let slots = |operation: &Operation| {
            // Answered rows are seed state for seeded replay, not a result:
            // strict replay of that read diverges and goes to seeded replay.
            let state = |e: &Effect| e.call.statement().is_some();
            let effects = (operation.effects.iter()).filter(|e| !(e.answered && state(e)));
            let slot = |effect: &Effect| Slot {
                effect: effect.clone(),
                used: false,
            };
            (operation.id.clone(), effects.map(slot).collect())
        };
        let operations = capture.operations().map(slots).collect();
        let others = capture.operations().filter(|op| op.id != capture.target.id);
        let names = others.map(|op| (op.id.clone(), op.name.clone())).collect();
        Matcher {
            operations,
            names,
            seeded: false,
            pending: (capture.pending_wait_ms()).map(|ms| (capture.target.id.clone(), ms)),
        }
    }

    /// The recorded position and result for `call`, or the divergence reason.
    /// Seeded replay runs operations at the same time, so the reason names an
    /// operation that is not the target: `h0 (POST /signup): clock wall`.
    pub fn answer(&mut self, operation: &OperationId, call: &Call) -> Result<(u32, Value), String> {
        let answer = self.find(operation, call);
        answer.map_err(|reason| match self.names.get(operation) {
            Some(name) if name == operation.as_str() => format!("{operation}: {reason}"),
            Some(name) => format!("{operation} ({name}): {reason}"),
            None => reason,
        })
    }

    fn find(&mut self, operation: &OperationId, call: &Call) -> Result<(u32, Value), String> {
        let slots = self.operations.get_mut(operation).ok_or_else(|| {
            let summary = call.summary();
            format!("{summary} in operation {operation}, which the capture does not contain")
        })?;
        let (kind, key) = (call.kind(), call.key());
        // A timer's key is its kind only, so it also needs the same delay: a
        // driver's idle timer (pg's pool) must not take the app's timer.
        let same = |s: &Slot| kind != EffectKind::Timer || s.effect.call == *call;
        let free = |s: &&mut Slot| {
            let keyed = s.effect.call_key == key || masked_match(&s.effect, call);
            !s.used && s.effect.kind() == kind && keyed && same(s)
        };
        match slots.iter_mut().find(free) {
            Some(slot) => {
                slot.used = true;
                // A call pending at the crash never answers (decision 240).
                let pending = slot.effect.pending_ms.map(|_| json!({"pending": true}));
                Ok((
                    slot.effect.seq,
                    pending.unwrap_or_else(|| slot.effect.result.clone()),
                ))
            }
            // A timer is recorded when it fires. A timer with no recording was
            // cleared before it fired, so in replay it never fires. In the
            // target of a crash, a new timer that ends before the crash fires.
            None if kind == EffectKind::Timer => {
                let fires = match (call, &self.pending) {
                    (Call::Timer { delay_ms }, Some((id, wait_ms))) => {
                        id == operation && delay_ms < wait_ms
                    }
                    _ => false,
                };
                let elapsed = json!({ "ok": { "fired": true, "elapsed": true } });
                Ok((
                    u32::MAX,
                    fires
                        .then_some(elapsed)
                        .unwrap_or(json!({ "ok": { "fired": false } })),
                ))
            }
            None if kind == EffectKind::Clock && self.seeded => {
                let same = slots.iter().filter(|s| s.effect.call == *call);
                let latest = same.clone().rfind(|s| s.used).or(same.clone().next());
                let latest = latest.ok_or_else(|| call.summary())?;
                Ok((u32::MAX, latest.effect.result.clone()))
            }
            // An env read is known by its name only, so the name of another variable is no help.
            None if kind == EffectKind::Env => Err(call.summary()),
            None => Err(call.summary() + &nearest_difference(call, slots)),
        }
    }
}

/// Seeded replay: the first live state call of a driven operation that the
/// recording does not hold. A later stop can come from it (trial 11: a changed
/// cache write in the prefix made a later read `incomplete`). An answered read
/// is not in the recording by design, so it does not count.
pub fn first_left(capture: &Capture, calls: &[SeededCall]) -> Option<Divergence> {
    let mut matcher = Matcher::new(capture);
    let effects = capture.operations().flat_map(|op| &op.effects);
    let answered = (effects.filter(|e| e.answered)).map(|e| e.call_key.as_str());
    let answered: HashSet<&str> = answered.collect();
    let mut driven = calls.iter().filter(|c| {
        c.operation_id != capture.startup.id
            && is_ordered_state_call(&c.call)
            && !answered.contains(c.call.key().as_str())
    });
    driven.find_map(|seeded| {
        let (operation, call) = (&seeded.operation_id, &seeded.call);
        let reason = matcher.answer(operation, call).err()?;
        Some(Divergence::at(reason, operation, call, None))
    })
}

/// A recorded mask in a database parameter, a cache argument, or an outbound
/// JSON body matches any live value that redaction masks. The app can make the
/// value itself from recorded randomness, the recorded clock, or a constant,
/// so replay holds the real value where the recording holds its mask. Every
/// other value must be equal, so the call key is the recorded one.
fn masked_match(recorded: &Effect, live: &Call) -> bool {
    let list = |masks: &[Value], values: &[Value]| {
        if masks.len() != values.len() {
            return None;
        }
        let pairs = masks.iter().zip(values);
        let adopted: Vec<Option<Value>> = pairs.map(|(m, v)| with_recorded_masks(m, v)).collect();
        adopted.iter().any(Option::is_some).then(|| {
            let each = adopted.into_iter().zip(values);
            each.map(|(a, v)| a.unwrap_or_else(|| v.clone()))
                .collect::<Vec<_>>()
        })
    };
    let mut rebuilt = live.clone();
    let adopted = match (&recorded.call, &mut rebuilt) {
        (
            Call::Http {
                url: masked_url,
                headers: masked_headers,
                body: stored,
                ..
            },
            Call::Http {
                url, headers, body, ..
            },
        ) => {
            let url = adopt_url(masked_url, url);
            let headers = adopt_headers(masked_headers, headers);
            let body = match (stored, body) {
                (Body::Json { value: masks }, Body::Json { value }) => {
                    with_recorded_masks(masks, value).map(|adopted| *value = adopted)
                }
                (Body::Text { text: masks }, Body::Text { text }) => {
                    let whole = matches_mask(&json!(masks), &json!(text), None);
                    (whole || masked_text_matches(masks, text)).then(|| text.clone_from(masks))
                }
                _ => None,
            };
            (url || headers || body.is_some()).then_some(())
        }
        (stored, rebuilt) => {
            let masks = stored.statement().map(|(_, _, masks)| masks);
            let values = live.statement().map(|(_, _, values)| values);
            let params = masks.zip(values).and_then(|(m, v)| list(m, v));
            (params.zip(rebuilt.params_mut())).map(|(params, old)| *old = params)
        }
    };
    adopted.is_some() && rebuilt.key() == recorded.call_key
}

/// Delimiters of the parts of a URL that default masking masks one by one.
const URL_DELIMITERS: [char; 5] = ['/', '?', '&', '#', '='];

/// `live` with each URL part (a path segment, a query value, the fragment)
/// where `recorded` holds a mask (decision 244). Both need the same parts.
fn adopt_url(recorded: &str, live: &mut String) -> bool {
    let cut = |part: &'_ str| match part.strip_suffix(URL_DELIMITERS) {
        Some(text) => (text.to_owned(), part[text.len()..].to_owned()),
        None => (part.to_owned(), String::new()),
    };
    let recorded: Vec<(String, String)> =
        recorded.split_inclusive(URL_DELIMITERS).map(cut).collect();
    let parts: Vec<(String, String)> = live.split_inclusive(URL_DELIMITERS).map(cut).collect();
    let same_shape = recorded.len() == parts.len()
        && (recorded.iter().zip(&parts)).all(|(mask, part)| mask.1 == part.1);
    let masked = |(mask, part): (&(String, String), &(String, String))| {
        mask.0 != part.0 && is_masked(&pii::url_text(&mask.0))
    };
    if !same_shape || !recorded.iter().zip(&parts).any(masked) {
        return false;
    }
    let each = recorded.iter().zip(&parts).map(|pair| {
        let ((mask, delimiter), (part, _)) = pair;
        format!("{}{delimiter}", if masked(pair) { mask } else { part })
    });
    *live = each.collect();
    true
}

/// `live` with the recorded value of each header that holds a whole mask.
fn adopt_headers(recorded: &[(String, String)], live: &mut [(String, String)]) -> bool {
    let mut taken = false;
    for (name, value) in live.iter_mut() {
        let mask = recorded
            .iter()
            .find(|(n, v)| n.eq_ignore_ascii_case(name) && is_masked(v));
        if let Some((_, mask)) = mask.filter(|(_, mask)| mask != value) {
            value.clone_from(mask);
            taken = true;
        }
    }
    taken
}

/// The first field in which the closest unused recording of the same kind
/// differs from `call`, so a divergence names the exact change.
fn nearest_difference(call: &Call, slots: &[Slot]) -> String {
    let live = serde_json::to_value(call).unwrap_or(Value::Null);
    let mut best: Option<(usize, String)> = None;
    let unused = |s: &&Slot| !s.used && s.effect.kind() == call.kind();
    for slot in slots.iter().filter(unused) {
        let recorded = serde_json::to_value(&slot.effect.call).unwrap_or(Value::Null);
        let mut differences = Vec::new();
        json_differences("", Some(&recorded), Some(&live), &mut differences);
        // A missing field and null are the same call.
        differences.retain(|(_, l, r)| l.unwrap_or(&Value::Null) != r.unwrap_or(&Value::Null));
        let fewer = best.as_ref().is_none_or(|(n, _)| differences.len() < *n);
        if fewer && let Some((path, l, r)) = differences.first() {
            let (l, r) = (shown(*l, 120), shown(*r, 120));
            best = Some((differences.len(), format!("{path}: recorded {l}, now {r}")));
        }
    }
    let found = best.map(|(_, first)| format!(" (nearest recording differs at {first})"));
    found.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};
    use reproit_record::System;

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
        let mut rows = Effect::new(0, query(3), json!({"ok": {"rows": [{"id": 3}]}}));
        rows.answered = true;
        let env = Call::Env { name: "PAY".into() };
        let mut value = Effect::new(1, env.clone(), json!({"ok": {"value": "x"}}));
        value.answered = true;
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

    #[test]
    fn divergence_names_the_nearest_difference() {
        let effects = vec![Effect::new(0, query(1), json!("x"))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let error = matcher.answer(&capture.target.id, &query(2)).unwrap_err();
        assert!(error.contains("params[0]: recorded 1, now 2"), "{error}");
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
        pending.pending_ms = Some(5_000);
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
        let other = OperationId::startup();
        assert_eq!(matcher.answer(&other, &timer(1_000)).unwrap(), never);
    }
}
