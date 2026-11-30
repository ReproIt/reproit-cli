//! Canonical encoding, digests, and validation.
//!
//! Canonical JSON has sorted object keys and no whitespace. It is the form of
//! every stored capture, every call key input, and every replay frame, so
//! the same content always gives the same bytes.

use std::fmt::Write as _;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::capture::{Capture, Replayability};
use crate::limits::{
    BODY_BYTES, CAPTURE_BYTES, CHILD_OPERATIONS, EFFECTS_PER_OPERATION, PREFIX_OPERATIONS,
    TEXT_CHARS,
};
use crate::operation::{Input, Operation, OperationKind};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("capture is {size} bytes, above the limit of {limit} bytes")]
    TooLarge { size: usize, limit: usize },
    #[error("capture is not valid JSON for the record format: {0}")]
    Format(#[from] serde_json::Error),
    #[error("capture is not valid: {0}")]
    Invalid(String),
}

/// `sha256:<hex>` of `bytes`.
pub fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// The digest of the canonical JSON of `value`.
pub fn digest_json(value: &Value) -> String {
    digest(canonical_json(value).as_bytes())
}

/// JSON with sorted keys and no whitespace.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

/// The canonical JSON of any serializable value.
pub fn to_canonical<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    Ok(canonical_json(&serde_json::to_value(value)?))
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_scalar(&Value::String(key.clone()), out);
                out.push(':');
                write_canonical(item, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => write_scalar(scalar, out),
    }
}

fn write_scalar(value: &Value, out: &mut String) {
    // A scalar always serializes; the fallback keeps this function total.
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
    let _ = write!(out, "{text}");
}

/// Validates `capture` and returns its canonical bytes.
pub fn encode_capture(capture: &Capture) -> Result<Vec<u8>, DecodeError> {
    validate(capture)?;
    let bytes = to_canonical(capture)?.into_bytes();
    if bytes.len() > CAPTURE_BYTES {
        return Err(DecodeError::TooLarge {
            size: bytes.len(),
            limit: CAPTURE_BYTES,
        });
    }
    Ok(bytes)
}

/// Parses and validates a capture from untrusted bytes.
pub fn decode_capture(bytes: &[u8]) -> Result<Capture, DecodeError> {
    if bytes.len() > CAPTURE_BYTES {
        return Err(DecodeError::TooLarge {
            size: bytes.len(),
            limit: CAPTURE_BYTES,
        });
    }
    let capture: Capture = serde_json::from_slice(bytes)?;
    validate(&capture)?;
    Ok(capture)
}

/// Checks every rule that the types alone cannot hold.
pub fn validate(capture: &Capture) -> Result<(), DecodeError> {
    let invalid = |message: String| Err(DecodeError::Invalid(message));
    if capture.startup.kind() != OperationKind::Startup {
        return invalid("startup operation must have kind startup".into());
    }
    if capture.prefix.len() > PREFIX_OPERATIONS {
        return invalid(format!(
            "prefix has {} operations, above the limit of {PREFIX_OPERATIONS}",
            capture.prefix.len()
        ));
    }
    if capture.children.len() > CHILD_OPERATIONS {
        return invalid(format!(
            "capture has {} child operations, above the limit of {CHILD_OPERATIONS}",
            capture.children.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for operation in capture.operations() {
        if !seen.insert(&operation.id) {
            return invalid(format!("operation id {} is not unique", operation.id));
        }
        validate_operation(operation).map_err(DecodeError::Invalid)?;
    }
    for child in &capture.children {
        let Some(parent) = &child.parent else {
            return invalid(format!("child operation {} has no parent", child.id));
        };
        if !seen.contains(parent) {
            return invalid(format!(
                "child operation {} has unknown parent {parent}",
                child.id
            ));
        }
    }
    let inbound_too_large = matches!(
        &capture.target.input,
        Input::Http { body, .. } if body.is_digest_only()
    );
    if inbound_too_large && capture.replayability == Replayability::Complete {
        return invalid("target body is stored as a digest only, so capture is incomplete".into());
    }
    Ok(())
}

fn validate_operation(operation: &Operation) -> Result<(), String> {
    if operation.name.chars().count() > TEXT_CHARS {
        return Err(format!("operation {} name is too long", operation.id));
    }
    if operation.effects.len() > EFFECTS_PER_OPERATION {
        return Err(format!(
            "operation {} has {} effects, above the limit of {EFFECTS_PER_OPERATION}",
            operation.id,
            operation.effects.len()
        ));
    }
    for (index, effect) in operation.effects.iter().enumerate() {
        if effect.seq as usize != index {
            return Err(format!(
                "operation {} effect {index} has seq {}",
                operation.id, effect.seq
            ));
        }
        if effect.call_key != effect.call.key() {
            return Err(format!(
                "operation {} effect {index} has a wrong call key",
                operation.id
            ));
        }
    }
    let body_size = match &operation.input {
        Input::Http { body, .. } => body.size(),
        _ => 0,
    };
    let body_stored = match &operation.input {
        Input::Http { body, .. } => !body.is_digest_only(),
        _ => true,
    };
    if body_stored && body_size > BODY_BYTES as u64 {
        return Err(format!(
            "operation {} body is above its limit",
            operation.id
        ));
    }
    if operation.outcome.body_digest != operation.outcome.body.digest() {
        return Err(format!(
            "operation {} outcome has a wrong body digest",
            operation.id
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;
    use crate::body::Body;
    use crate::capture::{CaptureId, Label, Revision};
    use crate::effect::{Call, Effect};
    use crate::operation::OperationId;
    use crate::outcome::Outcome;

    pub(crate) fn operation(id: &str, input: Input, effects: Vec<Effect>) -> Operation {
        Operation {
            id: OperationId::try_from(id.to_owned()).unwrap(),
            name: "GET /todos".into(),
            parent: None,
            input,
            effects,
            outcome: Outcome::new(200, vec![], Body::Empty, None),
        }
    }

    pub(crate) fn sample_capture() -> Capture {
        let request = Input::Http {
            method: "GET".into(),
            path: "/todos".into(),
            headers: vec![],
            body: Body::Empty,
        };
        let effect = Effect::new(
            0,
            Call::Database {
                sql: "SELECT 1".into(),
                params: vec![],
            },
            json!({"rows": []}),
        );
        Capture {
            id: CaptureId::try_from("c1".to_owned()).unwrap(),
            label: Label::Success,
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "rust".into(),
            sdk_version: "0.1.0".into(),
            request_id: None,
            captured_at_ms: 1,
            replayability: Replayability::Complete,
            startup: operation("startup", Input::Startup {}, vec![]),
            prefix: vec![],
            target: operation("h1", request, vec![effect]),
            children: vec![],
            expected: Outcome::new(200, vec![], Body::Empty, None),
            ported: None,
            crash: None,
        }
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let value = json!({"b": {"d": 1, "c": [2, {"f": 3, "e": 4}]}, "a": "x"});
        assert_eq!(
            canonical_json(&value),
            r#"{"a":"x","b":{"c":[2,{"e":4,"f":3}],"d":1}}"#
        );
    }

    #[test]
    fn capture_round_trips() {
        let capture = sample_capture();
        let bytes = encode_capture(&capture).unwrap();
        assert_eq!(decode_capture(&bytes).unwrap(), capture);
    }

    #[test]
    fn capture_without_revision_is_rejected() {
        let mut value = serde_json::to_value(sample_capture()).unwrap();
        value["revision"] = json!("");
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(matches!(
            decode_capture(&bytes),
            Err(DecodeError::Format(_))
        ));
    }

    #[test]
    fn tampered_call_key_is_rejected() {
        let mut capture = sample_capture();
        capture.target.effects[0].call_key = digest(b"other");
        assert!(matches!(
            encode_capture(&capture),
            Err(DecodeError::Invalid(_))
        ));
    }

    #[test]
    fn effect_limit_holds_at_and_above_boundary() {
        let clock = |seq| {
            Effect::new(
                seq,
                Call::Clock {
                    source: "wall".into(),
                },
                json!(0),
            )
        };
        let mut capture = sample_capture();
        capture.target.effects = (0..u32::try_from(EFFECTS_PER_OPERATION).unwrap())
            .map(clock)
            .collect();
        assert!(validate(&capture).is_ok());
        capture
            .target
            .effects
            .push(clock(u32::try_from(EFFECTS_PER_OPERATION).unwrap()));
        assert!(validate(&capture).is_err());
    }

    #[test]
    fn prefix_and_child_limits_hold_at_and_above_boundary() {
        let mut capture = sample_capture();
        capture.prefix = (0..PREFIX_OPERATIONS)
            .map(|index| operation(&format!("p{index}"), Input::Task {}, vec![]))
            .collect();
        assert!(validate(&capture).is_ok());
        capture
            .prefix
            .push(operation("p-extra", Input::Task {}, vec![]));
        assert!(validate(&capture).is_err());

        let mut capture = sample_capture();
        let child = |index: usize| {
            let mut child = operation(&format!("h1/t{index}"), Input::Task {}, vec![]);
            child.parent = Some(capture.target.id.clone());
            child
        };
        capture.children = (0..CHILD_OPERATIONS).map(child).collect();
        assert!(validate(&capture).is_ok());
        capture.children.push(child(CHILD_OPERATIONS));
        assert!(validate(&capture).is_err());
    }

    #[test]
    fn capture_file_limit_holds_beyond_boundary() {
        let oversized = vec![b' '; CAPTURE_BYTES + 1];
        assert!(matches!(
            decode_capture(&oversized),
            Err(DecodeError::TooLarge { .. })
        ));
    }

    #[test]
    fn digest_only_target_body_requires_incomplete() {
        let mut capture = sample_capture();
        capture.target.input = Input::Http {
            method: "POST".into(),
            path: "/upload".into(),
            headers: vec![],
            body: Body::capture(&vec![b'a'; BODY_BYTES + 1], None, BODY_BYTES),
        };
        assert!(validate(&capture).is_err());
        capture.replayability = Replayability::Incomplete {
            reason: "inbound body above limit".into(),
        };
        assert!(validate(&capture).is_ok());
    }
}
