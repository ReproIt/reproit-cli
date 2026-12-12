//! Canonical encoding, digests, and validation. Canonical JSON has sorted
//! object keys and no whitespace. Stored captures, call keys, and replay
//! frames use it, so the same content always gives the same bytes.

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::capture::{Capture, FORMAT, Replayability, newer_format};
use crate::limits::{
    BODY_BYTES, CAPTURE_BYTES, CHILD_OPERATIONS, EFFECTS_PER_OPERATION, PREFIX_OPERATIONS,
    SUBJECTS_PER_CAPTURE, TEXT_CHARS,
};
use crate::operation::{Input, Operation, OperationId, OperationKind};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("capture is {size} bytes, above the limit of {limit} bytes")]
    TooLarge { size: usize, limit: usize },
    #[error("capture is not valid JSON for the record format: {0}")]
    Format(#[from] serde_json::Error),
    #[error("capture is not valid: {0}")]
    Invalid(String),
    #[error("{}", newer_format("capture", *found))]
    Newer { found: u64 },
}

/// `sha256:<hex>` of `bytes`.
pub fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

pub fn digest_json(value: &Value) -> String {
    digest(canonical_json(value).as_bytes())
}

pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let field = |(key, item)| format!("{}:{}", scalar_json(key), canonical_json(item));
            let fields: Vec<String> = entries.into_iter().map(field).collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        scalar => scalar_json(scalar),
    }
}

pub fn to_canonical<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    Ok(canonical_json(&serde_json::to_value(value)?))
}

fn scalar_json<T: Serialize + ?Sized>(value: &T) -> String {
    // A string or a JSON scalar always serializes. The fallback keeps this total.
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

fn check_size(size: usize) -> Result<(), DecodeError> {
    let limit = CAPTURE_BYTES;
    let too_large = DecodeError::TooLarge { size, limit };
    (size <= limit).then_some(()).ok_or(too_large)
}

pub fn encode_capture(capture: &Capture) -> Result<Vec<u8>, DecodeError> {
    validate(capture).map_err(DecodeError::Invalid)?;
    let bytes = to_canonical(capture)?.into_bytes();
    check_size(bytes.len())?;
    Ok(bytes)
}

/// Parses and validates a capture from untrusted bytes.
pub fn decode_capture(bytes: &[u8]) -> Result<Capture, DecodeError> {
    check_size(bytes.len())?;
    check_format(bytes)?;
    let capture: Capture = serde_json::from_slice(bytes)?;
    validate(&capture).map_err(DecodeError::Invalid)?;
    Ok(capture)
}

/// Reads the format before the rest, so a newer capture with fields this build
/// does not know gives the upgrade error, not a schema error.
fn check_format(bytes: &[u8]) -> Result<(), DecodeError> {
    #[derive(serde::Deserialize)]
    struct Head {
        format: Option<Value>,
    }
    let Head { format } = serde_json::from_slice(bytes)?;
    let format = format.ok_or_else(|| DecodeError::Invalid("it has no format field".into()))?;
    let invalid = |text: String| Err(DecodeError::Invalid(text));
    match format.as_u64() {
        Some(found) if found > u64::from(FORMAT) => Err(DecodeError::Newer { found }),
        Some(found) if found == u64::from(FORMAT) => Ok(()),
        Some(found @ 1..) => invalid(format!(
            "it has format {found}, and this reproit reads only format {FORMAT}, where a call \
             is a start and an end (decision 279). Capture the bug again, and keep it again"
        )),
        _ => invalid(format!("format {format} is not a format version")),
    }
}

/// Checks every rule that the types alone cannot hold.
fn validate(capture: &Capture) -> Result<(), String> {
    if capture.startup.kind() != OperationKind::Startup {
        return Err("startup operation must have kind startup".into());
    }
    let (prefix, children) = (capture.prefix.len(), capture.children.len());
    at_most("prefix", prefix, "operations", PREFIX_OPERATIONS)?;
    at_most("capture", children, "child operations", CHILD_OPERATIONS)?;
    validate_subjects(capture)?;
    let mut seen = std::collections::HashSet::new();
    for operation in capture.operations() {
        if !seen.insert(&operation.id) {
            return Err(format!("operation id {} is not unique", operation.id));
        }
        validate_operation(operation)?;
    }
    for child in &capture.children {
        let Some(parent) = &child.parent else {
            return Err(format!("child operation {} has no parent", child.id));
        };
        if !seen.contains(parent) {
            let id = &child.id;
            return Err(format!("child operation {id} has unknown parent {parent}"));
        }
    }
    // A cut names an operation at the effect limit once (decision 306). A
    // body that replay cannot send makes the whole capture incomplete.
    let cut = capture.replayability.cut();
    let full = |id: &OperationId| {
        let at_limit = |op: &Operation| op.id == *id && op.effects.len() == EFFECTS_PER_OPERATION;
        capture.operations().any(at_limit)
    };
    let wrong = |(i, id): (usize, &OperationId)| cut[..i].contains(id) || !full(id);
    if cut.iter().enumerate().any(wrong) {
        return Err("a cut operation is not an operation at the effect limit".into());
    }
    if let Input::Http { body, .. } = &capture.target.input
        && body.is_digest_only()
        && (capture.replayability == Replayability::Complete || !cut.is_empty())
    {
        return Err("target body is stored as a digest only, so capture is incomplete".into());
    }
    Ok(())
}

/// Subjects become object keys, so their shape is checked.
fn validate_subjects(capture: &Capture) -> Result<(), String> {
    let subjects = &capture.subjects;
    at_most("capture", subjects.len(), "subjects", SUBJECTS_PER_CAPTURE)?;
    let hex = |text: &String, len| {
        text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !subjects.iter().all(|s| hex(s, 32)) || !subjects.windows(2).all(|w| w[0] < w[1]) {
        return Err("subjects must be sorted, distinct, 32 lowercase hex characters".into());
    }
    if capture.mask_key.as_ref().is_some_and(|key| !hex(key, 16)) {
        return Err("mask_key must be 16 lowercase hex characters".into());
    }
    Ok(())
}

fn at_most(what: &str, count: usize, items: &str, limit: usize) -> Result<(), String> {
    let message = format!("{what} has {count} {items}, above the limit of {limit}");
    if count > limit { Err(message) } else { Ok(()) }
}

fn validate_operation(operation: &Operation) -> Result<(), String> {
    let what = format!("operation {}", operation.id);
    if operation.name.chars().count() > TEXT_CHARS {
        return Err(format!("{what} name is too long"));
    }
    let effects = operation.effects.len();
    at_most(&what, effects, "effects", EFFECTS_PER_OPERATION)?;
    for (index, effect) in operation.effects.iter().enumerate() {
        if effect.seq as usize != index {
            return Err(format!("{what} effect {index} has seq {}", effect.seq));
        }
        if effect.call_key != effect.call.key() {
            return Err(format!("{what} effect {index} has a wrong call key"));
        }
    }
    if let Input::Http { body, .. } = &operation.input
        && body.to_bytes().is_some_and(|b| b.len() > BODY_BYTES)
    {
        return Err(format!("{what} body is above its limit"));
    }
    if operation.outcome.body_digest != operation.outcome.body.digest() {
        return Err(format!("{what} outcome has a wrong body digest"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;
    use crate::body::Body;
    use crate::capture::{CaptureId, Format, Label, Revision};
    use crate::effect::{Call, Effect, System};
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
            span: None,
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
                system: System::Postgres,
                sql: "SELECT 1".into(),
                params: vec![],
            },
            json!({"rows": []}),
        );
        Capture {
            format: Format::CURRENT,
            id: CaptureId::try_from("f-1".to_owned()).unwrap(),
            label: Label::Success,
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "rust".into(),
            os: None,
            sdk_version: "0.1.0".into(),
            request_id: None,
            captured_at_ms: 1,
            replayability: Replayability::Complete,
            startup: operation("startup", Input::Startup {}, vec![]),
            prefix: vec![],
            target: operation("h1", request, vec![effect]),
            children: vec![],
            expected: Outcome::new(200, vec![], Body::Empty, None),
            expect: crate::Expect::Recorded,
            ported: None,
            crash: None,
            mask_key: None,
            subjects: vec![],
            proof: None,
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
    fn subjects_hold_their_limit_and_shape() {
        let mut capture = sample_capture();
        let hexes = |n: usize| (0..n).map(|i| format!("{i:032x}")).collect::<Vec<_>>();
        capture.subjects = hexes(SUBJECTS_PER_CAPTURE);
        capture.mask_key = Some("0123456789abcdef".into());
        let bytes = encode_capture(&capture).unwrap();
        assert_eq!(decode_capture(&bytes).unwrap(), capture);
        capture.subjects = hexes(SUBJECTS_PER_CAPTURE + 1);
        assert!(encode_capture(&capture).is_err());
        let a = "a".repeat(32);
        for bad in [
            vec!["b".repeat(32), a.clone()],
            vec![a.clone(), a],
            vec!["A".repeat(32)],
        ] {
            capture.subjects = bad;
            assert!(encode_capture(&capture).is_err());
        }
        capture.subjects = vec!["../x".into()];
        assert!(encode_capture(&capture).is_err());
        capture.subjects = vec![];
        capture.mask_key = Some("key".into());
        assert!(encode_capture(&capture).is_err());
    }

    #[test]
    fn format_two_reads_and_is_written() {
        let bytes = encode_capture(&sample_capture()).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["format"], json!(2));
        assert_eq!(decode_capture(&bytes).unwrap().format, Format::CURRENT);
    }

    /// Decision 278: format 1 stored a call as a request and a result, so no
    /// build reads it. The error says why and what to do.
    #[test]
    fn format_one_is_refused_with_its_reason() {
        let mut value = serde_json::to_value(sample_capture()).unwrap();
        value["format"] = json!(1);
        let error = decode_capture(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(matches!(error, DecodeError::Invalid(_)), "{error}");
        let text = error.to_string();
        assert!(
            text.contains("format 1") && text.contains("Capture the bug again"),
            "{text}"
        );
    }

    #[test]
    fn newer_format_gives_the_upgrade_error_before_the_schema() {
        let mut value = serde_json::to_value(sample_capture()).unwrap();
        value["format"] = json!(3);
        value["a_field_of_format_3"] = json!({"x": 1});
        value["label"] = json!("a label of format 3");
        let error = decode_capture(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(matches!(error, DecodeError::Newer { found: 3 }));
        assert_eq!(
            error.to_string(),
            "capture has format 3, but this reproit reads format 2. \
             Upgrade the reproit CLI."
        );
    }

    #[test]
    fn missing_or_wrong_format_is_invalid() {
        let mut value = serde_json::to_value(sample_capture()).unwrap();
        value.as_object_mut().unwrap().remove("format");
        let error = decode_capture(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "capture is not valid: it has no format field"
        );
        for (bad, shown) in [(json!(0), "0"), (json!("1"), r#""1""#)] {
            value["format"] = bad;
            let error = decode_capture(&serde_json::to_vec(&value).unwrap()).unwrap_err();
            let expected = format!("capture is not valid: format {shown} is not a format version");
            assert_eq!(error.to_string(), expected);
        }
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
            cut: vec![],
        };
        assert!(validate(&capture).is_ok());
        // A cut leaves the start of the target to replay, but not its body.
        let clock = |seq| {
            Effect::new(
                seq,
                Call::Clock {
                    source: "wall".into(),
                },
                json!(0),
            )
        };
        let limit = u32::try_from(EFFECTS_PER_OPERATION).unwrap();
        capture.target.effects = (0..limit).map(clock).collect();
        capture.replayability = Replayability::Incomplete {
            reason: "cut".into(),
            cut: vec![capture.target.id.clone()],
        };
        assert!(validate(&capture).is_err());
    }

    /// Decision 306: a cut names an operation at the effect limit, once.
    #[test]
    fn a_cut_names_an_operation_at_the_effect_limit() {
        let clock = |seq| {
            Effect::new(
                seq,
                Call::Clock {
                    source: "wall".into(),
                },
                json!(0),
            )
        };
        let limit = u32::try_from(EFFECTS_PER_OPERATION).unwrap();
        let mut capture = sample_capture();
        let target = capture.target.id.clone();
        let cut = |cut| Replayability::Incomplete {
            reason: "cut".into(),
            cut,
        };
        capture.replayability = cut(vec![target.clone()]);
        assert!(validate(&capture).is_err(), "below the limit");
        capture.target.effects = (0..limit).map(clock).collect();
        assert!(validate(&capture).is_ok());
        capture.replayability = cut(vec![target.clone(), target]);
        assert!(validate(&capture).is_err(), "named twice");
        capture.replayability = cut(vec![OperationId::try_from("h9".to_owned()).unwrap()]);
        assert!(validate(&capture).is_err(), "not in the capture");
    }
}
