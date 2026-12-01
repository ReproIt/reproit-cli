//! Finds the recorded result for a live call during replay.
//!
//! A call matches an unused recorded effect of the same operation with the
//! same kind and call key. When several match, the earliest recorded one
//! wins. A call with no match is a divergence: replay never uses a live
//! system.

use std::collections::HashMap;

use reproit_record::{Call, Capture, Effect, EffectKind, OperationId};
use serde_json::{Value, json};

use crate::compare::{json_differences, shown};

pub struct Matcher {
    operations: HashMap<OperationId, Vec<Slot>>,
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
        let mut operations = HashMap::new();
        for operation in capture.operations() {
            let effects = operation.effects.iter().cloned();
            let slots = effects.map(|effect| Slot {
                effect,
                used: false,
            });
            operations.insert(operation.id.clone(), slots.collect());
        }
        Matcher {
            operations,
            seeded: false,
        }
    }

    /// The recorded position and result for `call`, or the divergence reason.
    pub fn answer(&mut self, operation: &OperationId, call: &Call) -> Result<(u32, Value), String> {
        let Some(slots) = self.operations.get_mut(operation) else {
            return Err(format!(
                "{} in operation {operation}, which the capture does not contain",
                call.summary()
            ));
        };
        let kind = call.kind();
        let key = call.key();
        let found = slots
            .iter_mut()
            .find(|slot| !slot.used && slot.effect.kind() == kind && slot.effect.call_key == key);
        match found {
            Some(slot) => {
                slot.used = true;
                Ok((slot.effect.seq, slot.effect.result.clone()))
            }
            // A timer is recorded when it fires. A timer with no recording was
            // cleared before it fired, so in replay it never fires.
            None if kind == EffectKind::Timer => {
                Ok((u32::MAX, json!({ "ok": { "fired": false } })))
            }
            // Runtimes and libraries read the environment depending on the
            // terminal and on optional features (Node.js reads FORCE_COLOR when
            // it prints). A read with no recording is not I/O, and the replay
            // environment holds no secret, so it answers "not present".
            None if kind == EffectKind::Env => Ok((u32::MAX, json!({ "error": "not_present" }))),
            None if kind == EffectKind::Clock && self.seeded => {
                let same = slots.iter().filter(|s| s.effect.call == *call);
                let latest = same
                    .clone()
                    .rfind(|s| s.used)
                    .or_else(|| same.clone().next());
                latest
                    .map(|slot| (u32::MAX, slot.effect.result.clone()))
                    .ok_or_else(|| call.summary())
            }
            None => {
                let nearest = nearest_difference(call, slots.iter().filter(|s| !s.used));
                Err(format!("{}{nearest}", call.summary()))
            }
        }
    }

    /// Replaces the recorded result of one effect: `reproit debug --set`.
    pub fn set_result(
        &mut self,
        operation: &OperationId,
        seq: u32,
        result: Value,
    ) -> Result<(), String> {
        let slot = self
            .operations
            .get_mut(operation)
            .and_then(|slots| slots.iter_mut().find(|slot| slot.effect.seq == seq))
            .ok_or_else(|| format!("operation {operation} has no effect {seq}"))?;
        slot.effect.result = result;
        Ok(())
    }
}

/// The first field in which the closest unused recording of the same kind
/// differs from `call`, so a divergence names the exact change.
fn nearest_difference<'a>(call: &Call, unused: impl Iterator<Item = &'a Slot>) -> String {
    let live = serde_json::to_value(call).unwrap_or(Value::Null);
    let mut best: Option<(usize, String)> = None;
    for slot in unused.filter(|slot| slot.effect.kind() == call.kind()) {
        let recorded = serde_json::to_value(&slot.effect.call).unwrap_or(Value::Null);
        let mut differences = Vec::new();
        json_differences("", Some(&recorded), Some(&live), &mut differences);
        // A missing field and null are the same call.
        differences.retain(|(_, l, r)| l.unwrap_or(&Value::Null) != r.unwrap_or(&Value::Null));
        if best
            .as_ref()
            .is_none_or(|(count, _)| differences.len() < *count)
            && let Some((path, l, r)) = differences.first()
        {
            let first = format!(
                "{path}: recorded {}, now {}",
                shown(*l, 120),
                shown(*r, 120)
            );
            best = Some((differences.len(), first));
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

    #[test]
    fn missing_timer_never_fires_and_missing_env_is_not_present() {
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        let timer = matcher
            .answer(&target, &Call::Timer { delay_ms: 5 })
            .unwrap();
        assert_eq!(timer.1, json!({ "ok": { "fired": false } }));
        let env = matcher
            .answer(&target, &Call::Env { name: "X".into() })
            .unwrap();
        assert_eq!(env.1, json!({ "error": "not_present" }));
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
        assert!(
            seeded.answer(&target, &wall).is_err(),
            "no recording of that clock"
        );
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
}
