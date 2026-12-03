//! Finds the recorded result for a live call during replay.
//!
//! A call matches an unused recorded effect of the same operation with the
//! same kind and call key. When several match, the earliest recorded one
//! wins. A call with no match is a divergence: replay never uses a live
//! system.

use std::collections::HashMap;

use reproit_record::{Call, Capture, Effect, EffectKind, Operation, OperationId};
use serde_json::{Value, json};

use crate::compare::{json_differences, shown};
use crate::redact::is_masked;

pub struct Matcher {
    operations: HashMap<OperationId, Vec<Slot>>,
    /// The name of each operation other than the target, for divergences.
    names: HashMap<OperationId, String>,
    /// Seeded replay: database work runs live, so drivers read the clock a
    /// different number of times. An extra clock read repeats the latest
    /// recorded value of that clock in the operation.
    pub seeded: bool,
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
            let state = |e: &Effect| matches!(e.kind(), EffectKind::Database | EffectKind::Cache);
            let effects = operation
                .effects
                .iter()
                .filter(|e| !(e.answered && state(e)));
            let effects = effects.cloned();
            let slots = effects.map(|effect| Slot {
                effect,
                used: false,
            });
            (operation.id.clone(), slots.collect())
        };
        let operations = capture.operations().map(slots).collect();
        let others = capture.operations().filter(|op| op.id != capture.target.id);
        let names = others.map(|op| (op.id.clone(), op.name.clone())).collect();
        Matcher {
            operations,
            names,
            seeded: false,
        }
    }

    /// The recorded position and result for `call`, or the divergence reason.
    /// The reason names an operation that is not the target, for example
    /// `h0 (POST /signup): clock wall`. Seeded replay runs operations at the
    /// same time, so only the matcher knows which one diverged.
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
            let keyed = s.effect.call_key == key || masked_params_match(&s.effect, call);
            !s.used && s.effect.kind() == kind && keyed && same(s)
        };
        match slots.iter_mut().find(free) {
            Some(slot) => {
                slot.used = true;
                Ok((slot.effect.seq, slot.effect.result.clone()))
            }
            // A timer is recorded when it fires. A timer with no recording was
            // cleared before it fired, so in replay it never fires.
            None if kind == EffectKind::Timer => {
                Ok((u32::MAX, json!({ "ok": { "fired": false } })))
            }
            None if kind == EffectKind::Clock && self.seeded => {
                let same = slots.iter().filter(|s| s.effect.call == *call);
                let latest = same.clone().rfind(|s| s.used).or(same.clone().next());
                let latest = latest.ok_or_else(|| call.summary())?;
                Ok((u32::MAX, latest.effect.result.clone()))
            }
            // An env read is known by its name only, so the name of another
            // variable is no help.
            None if kind == EffectKind::Env => Err(call.summary()),
            None => Err(call.summary() + &nearest_difference(call, slots)),
        }
    }

    /// Replaces the recorded result of one effect: `reproit debug --set`.
    pub fn set_result(&mut self, op: &OperationId, seq: u32, result: Value) -> Result<(), String> {
        let mut slots = self.operations.get_mut(op).into_iter().flatten();
        let slot = slots.find(|slot| slot.effect.seq == seq);
        let slot = slot.ok_or_else(|| format!("operation {op} has no effect {seq}"))?;
        slot.effect.result = result;
        Ok(())
    }
}

/// A recorded mask in a database parameter matches any live string. The app
/// can make the value itself from recorded randomness (a reset code), so
/// replay holds the real value where the recording holds its mask.
fn masked_params_match(recorded: &Effect, live: &Call) -> bool {
    let (Call::Database { params: masks, .. }, Call::Database { sql, params }) =
        (&recorded.call, live)
    else {
        return false;
    };
    let masked = |value: &Value| value.as_str().is_some_and(is_masked);
    if masks.len() != params.len() || !masks.iter().any(masked) {
        return false;
    }
    let pick = |(mask, value): (&Value, &Value)| {
        if masked(mask) && value.is_string() {
            mask.clone()
        } else {
            value.clone()
        }
    };
    let params = masks.iter().zip(params).map(pick).collect();
    let sql = sql.clone();
    Call::Database { sql, params }.key() == recorded.call_key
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
    best.map_or_else(String::new, |(_, first)| {
        format!(" (nearest recording differs at {first})")
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};

    fn query(id: i64) -> Call {
        Call::Database {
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

    #[test]
    fn set_result_changes_one_effect() {
        let effects = vec![Effect::new(0, query(1), json!("old"))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        matcher.set_result(&target, 0, json!("new")).unwrap();
        assert_eq!(matcher.answer(&target, &query(1)).unwrap().1, json!("new"));
        assert!(matcher.set_result(&target, 9, json!(0)).is_err());
    }

    /// A positional parameter masked by its column name holds a value the
    /// app made from recorded randomness. Replay sends the real value.
    #[test]
    fn a_masked_parameter_matches_any_string() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let insert = |code: Value, n: i64| Call::Database {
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
}
