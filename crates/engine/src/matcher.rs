//! Finds the recorded result for a live call during replay.
//!
//! A call matches an unused recorded effect of the same operation with the
//! same kind and call key. When several match, the earliest recorded one
//! wins. A call with no match is a divergence: replay never uses a live
//! system.

use std::collections::HashMap;

use reproit_record::{Call, Capture, Effect, EffectKind, OperationId};
use serde_json::{Value, json};

pub struct Matcher {
    operations: HashMap<OperationId, Vec<Slot>>,
}

struct Slot {
    effect: Effect,
    used: bool,
}

impl Matcher {
    pub fn new(capture: &Capture) -> Matcher {
        let operations = capture
            .operations()
            .map(|operation| {
                let slots = operation
                    .effects
                    .iter()
                    .map(|effect| Slot {
                        effect: effect.clone(),
                        used: false,
                    })
                    .collect();
                (operation.id.clone(), slots)
            })
            .collect();
        Matcher { operations }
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
        differing_leaves("", &recorded, &live, &mut differences);
        if best
            .as_ref()
            .is_none_or(|(count, _)| differences.len() < *count)
            && let Some(first) = differences.first()
        {
            best = Some((differences.len(), first.clone()));
        }
    }
    best.map_or_else(String::new, |(_, first)| {
        format!(" (nearest recording differs at {first})")
    })
}

fn differing_leaves(path: &str, recorded: &Value, live: &Value, out: &mut Vec<String>) {
    match (recorded, live) {
        (Value::Object(left), Value::Object(right)) => {
            let keys: std::collections::BTreeSet<&String> =
                left.keys().chain(right.keys()).collect();
            for key in keys {
                let (l, r) = (
                    left.get(key).unwrap_or(&Value::Null),
                    right.get(key).unwrap_or(&Value::Null),
                );
                differing_leaves(&format!("{path}.{key}"), l, r, out);
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (l, r)) in left.iter().zip(right).enumerate() {
                differing_leaves(&format!("{path}[{index}]"), l, r, out);
            }
        }
        (l, r) if l != r => {
            let show = |v: &Value| v.to_string().chars().take(120).collect::<String>();
            out.push(format!("{path}: recorded {}, now {}", show(l), show(r)));
        }
        _ => {}
    }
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
