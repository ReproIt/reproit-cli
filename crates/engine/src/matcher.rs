//! Finds the recorded result for a live call during replay.
//!
//! A call matches an unused recorded effect of the same operation with the
//! same kind and call key. When several match, the earliest recorded one
//! wins. A call with no match is a divergence: replay never uses a live
//! system.

use std::collections::HashMap;

use reproit_record::{Call, Capture, Effect, OperationId};
use serde_json::Value;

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
            None => Err(call.summary()),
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
