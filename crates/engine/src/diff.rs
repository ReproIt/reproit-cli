//! Root cause: what is different about failing requests. It reads only
//! stored captures and does no replay.
//!
//! A capture becomes a list of leaves, one field and one JSON value each:
//! input fields first, then the target's effects. An effect is named by its
//! shape and by its occurrence of that shape, so the same call aligns across
//! captures when its values differ. Masks compare by their text and show as
//! `<redacted>`.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::mem::discriminant;

use reproit_record::effect::is_secret_header;
use reproit_record::limits::{DIFF_CAPTURES, DIFF_LEAVES, DIFF_LINES};
use reproit_record::{Capture, EffectKind, Label};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::compare::{TRANSPORT_HEADERS, shown};
use crate::redact::is_masked;

type Leaf = (String, Value);
type Fields<'a> = HashMap<&'a str, &'a Value>;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Difference {
    pub field: String,
    /// Absent when the field is missing on that side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<Value>,
}

impl std::fmt::Display for Difference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |v: &Option<Value>| v.as_ref().map_or("absent".into(), |v| shown(Some(v), 80));
        let (field, failure, success) = (&self.field, side(&self.failure), side(&self.success));
        write!(formatter, "{field}: failure {failure}, success {success}")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Diff {
    pub failures: Vec<String>,
    pub successes: Vec<String>,
    pub differences: Vec<Difference>,
    /// Differences after the first `DIFF_LINES`, which are not listed.
    pub omitted: usize,
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum DiffError {
    #[error("capture {0} is not a failure")]
    NotFailure(String),
    #[error("no stored failure has error identity {0}")]
    NoFailure(String),
    #[error(
        "no stored success of route {0} to compare with. Get one: find the request ID of a \
         good request to this route in your logs, then run `reproit want <request-id>`"
    )]
    NoSuccess(String),
}

/// The success of the failure's route whose path (the shapes of its effects)
/// is closest by edit distance. A tie goes to the newest.
pub fn closest_success<'a>(failure: &Capture, captures: &'a [Capture]) -> Option<&'a Capture> {
    let path = |c: &Capture| -> Vec<String> {
        let effects = c.target.effects.iter();
        effects.map(|e| e.call.shape()).collect()
    };
    let wanted = path(failure);
    let key = |c: &&Capture| (edit_distance(&wanted, &path(c)), Reverse(c.captured_at_ms));
    successes(&failure.target.name, captures)
        .into_iter()
        .min_by_key(key)
}

/// One failure against the closest success of its route: input first, then
/// effects in the failure's order, then effects only the success has.
pub fn diff_failure(failure: &Capture, captures: &[Capture]) -> Result<Diff, DiffError> {
    if failure.label != Label::Failure {
        return Err(DiffError::NotFailure(failure.id.to_string()));
    }
    let route = &failure.target.name;
    let success = closest_success(failure, captures).ok_or(DiffError::NoSuccess(route.clone()))?;
    let (left, right) = (leaves(failure), leaves(success));
    let (left_map, right_map) = (by_field(&left), by_field(&right));
    let mut found = Vec::new();
    for (field, value) in &left {
        let other = right_map.get(field.as_str()).copied();
        if other != Some(value) && !hidden(field, &right_map) {
            let rank = rank(true, field, value, &[other]);
            found.push((rank, difference(field, Some(value), other)));
        }
    }
    for (field, value) in &right {
        if !left_map.contains_key(field.as_str()) && !hidden(field, &left_map) {
            let rank = rank(true, field, value, &[None]);
            found.push((rank, difference(field, None, Some(value))));
        }
    }
    Ok(finish(&[failure], &[success], found))
}

/// The (field, value) pairs that all failures with error identity `identity`
/// share and no success of their route has. Fields whose value type differs
/// from the one type all successes have there come first.
pub fn diff_identity(identity: &str, captures: &[Capture]) -> Result<Diff, DiffError> {
    let has_identity = |c: &&Capture| {
        let error = c.target.outcome.error.as_ref();
        c.label == Label::Failure && error.is_some_and(|e| e.key() == identity)
    };
    let failures = newest(captures, has_identity);
    let first = *failures
        .first()
        .ok_or(DiffError::NoFailure(identity.into()))?;
    let route = &first.target.name;
    let successes = successes(route, captures);
    if successes.is_empty() {
        return Err(DiffError::NoSuccess(route.clone()));
    }
    let failure_leaves: Vec<Vec<Leaf>> = failures.iter().map(|c| leaves(c)).collect();
    let success_leaves: Vec<Vec<Leaf>> = successes.iter().map(|c| leaves(c)).collect();
    let others: Vec<Fields> = failure_leaves[1..].iter().map(|l| by_field(l)).collect();
    let success_maps: Vec<Fields> = success_leaves.iter().map(|l| by_field(l)).collect();
    let mut found = Vec::new();
    for (field, value) in &failure_leaves[0] {
        let at = |map: &Fields| map.get(field.as_str()).is_some_and(|v| *v == value);
        let seen: Vec<Option<&Value>> = (success_maps.iter())
            .map(|map| map.get(field.as_str()).copied())
            .collect();
        if others.iter().all(at) && !seen.contains(&Some(value)) {
            let (rank, newest) = (
                rank(false, field, value, &seen),
                seen.iter().flatten().next(),
            );
            found.push((rank, difference(field, Some(value), newest.copied())));
        }
    }
    Ok(finish(&failures, &successes, found))
}

fn successes<'a>(route: &str, captures: &'a [Capture]) -> Vec<&'a Capture> {
    newest(captures, |c| {
        c.label == Label::Success && c.target.name == route
    })
}

/// `captures` come newest first, as the sink lists them.
fn newest(captures: &[Capture], keep: impl Fn(&&Capture) -> bool) -> Vec<&Capture> {
    captures.iter().filter(keep).take(DIFF_CAPTURES).collect()
}

/// Lower ranks come first. A changed type ranks first: `null` where every
/// success has a number, and the success has the field with one type.
fn rank(input_first: bool, field: &str, value: &Value, seen: &[Option<&Value>]) -> u8 {
    let kind = discriminant(value);
    let first = seen.first().copied().flatten().map(discriminant);
    let one_type = seen.iter().all(|s| s.map(discriminant) == first);
    let changed = one_type && first.is_some_and(|first| first != kind);
    u8::from(input_first && !field.starts_with("input")) * 2 + u8::from(!changed)
}

/// A field of an effect that the other side lacks: the effect's presence
/// field already says so.
fn hidden(field: &str, other: &Fields) -> bool {
    let group = field.split_once(": ").map(|(group, _)| group);
    field.starts_with("effect") && group.is_some_and(|group| !other.contains_key(group))
}

fn difference(field: &str, failure: Option<&Value>, success: Option<&Value>) -> Difference {
    let show = |value: Option<&Value>| match value {
        Some(Value::String(text)) if is_masked(text) => Some(json!("<redacted>")),
        other => other.cloned(),
    };
    let (field, failure, success) = (field.to_owned(), show(failure), show(success));
    Difference {
        field,
        failure,
        success,
    }
}

/// Sorts by rank, stable, so equal ranks keep the failure's order.
fn finish(failures: &[&Capture], successes: &[&Capture], mut found: Vec<(u8, Difference)>) -> Diff {
    found.sort_by_key(|(rank, _)| *rank);
    let omitted = found.len().saturating_sub(DIFF_LINES);
    let differences = found.into_iter().take(DIFF_LINES).map(|(_, d)| d).collect();
    let ids = |captures: &[&Capture]| captures.iter().map(|c| c.id.to_string()).collect();
    Diff {
        failures: ids(failures),
        successes: ids(successes),
        differences,
        omitted,
    }
}

fn by_field(leaves: &[Leaf]) -> Fields<'_> {
    leaves
        .iter()
        .map(|(field, value)| (field.as_str(), value))
        .collect()
}

/// At most `DIFF_LEAVES` leaves. Clock, randomness, and spawned task IDs
/// differ on every request, so only the presence of those effects counts.
fn leaves(capture: &Capture) -> Vec<Leaf> {
    let mut out = Vec::new();
    let request_id = capture.request_id.as_deref();
    let plain = |value: Value| plain(value, request_id);
    let input = serde_json::to_value(&capture.target.input).unwrap_or_default();
    walk("input", &plain(input["input"].clone()), &mut out);
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for effect in &capture.target.effects {
        let shape = effect.call.shape();
        let count = occurrences.entry(shape.clone()).or_default();
        *count += 1;
        let group = match *count {
            1 => format!("effect {shape}"),
            n => format!("effect#{n} {shape}"),
        };
        walk(&group, &json!("present"), &mut out);
        let call = serde_json::to_value(&effect.call).unwrap_or_default();
        if !matches!(
            effect.kind(),
            EffectKind::Clock | EffectKind::Random | EffectKind::Spawn
        ) {
            walk(
                &format!("{group}: call"),
                &plain(call["call"].clone()),
                &mut out,
            );
            walk(&format!("{group}: $"), &effect.result, &mut out);
        }
    }
    out
}

/// Headers become an object without credential, transport, and request ID
/// headers, which differ on every request. A JSON body becomes its value.
fn plain(mut value: Value, request_id: Option<&str>) -> Value {
    if let Some(Value::Array(pairs)) = value.get("headers") {
        let kept = |pair: &Value| {
            let (name, text) = (pair[0].as_str()?.to_ascii_lowercase(), pair[1].as_str()?);
            let skip = is_secret_header(&name) || TRANSPORT_HEADERS.contains(&name.as_str());
            (!skip && Some(text) != request_id).then(|| (name, json!(text)))
        };
        value["headers"] = Value::Object(pairs.iter().filter_map(kept).collect::<Map<_, _>>());
    }
    if value["body"]["encoding"] == "json" {
        value["body"] = value["body"]["value"].take();
    }
    value
}

fn walk(path: &str, value: &Value, out: &mut Vec<Leaf>) {
    match value {
        _ if out.len() >= DIFF_LEAVES => {}
        Value::Object(map) if !map.is_empty() => {
            let each = |(key, item)| walk(&format!("{path}.{key}"), item, out);
            map.iter().for_each(each);
        }
        Value::Array(items) if !items.is_empty() => {
            let each = |(index, item)| walk(&format!("{path}[{index}]"), item, out);
            items.iter().enumerate().for_each(each);
        }
        leaf => out.push((path.to_owned(), leaf.clone())),
    }
}

/// Levenshtein distance between two paths, with one row of memory.
fn edit_distance(left: &[String], right: &[String]) -> usize {
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, b) in right.iter().enumerate() {
            let next = (diagonal + usize::from(a != b)).min(row[j].min(row[j + 1]) + 1);
            diagonal = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[right.len()]
}

#[cfg(test)]
mod tests {
    use reproit_record::{Call, CaptureId, Effect, ErrorIdentity};

    use super::*;
    use crate::test_support::{capture_with, http_input};

    const SQL: &str = "SELECT code, discount FROM coupons WHERE code = $1";
    const DISCOUNT: &str = "effect database SELECT code, discount FROM coupons WHERE code = $1: \
                            $.ok[0].discount";

    fn mask(hex: char) -> String {
        format!("redacted-{}@redacted.invalid", hex.to_string().repeat(32))
    }

    fn coupon(id: &str, at_ms: u64, code: &str, discount: &Value, email: &str) -> Capture {
        let input = http_input("POST", "/checkout", json!({"code": code, "email": email}));
        let effects = vec![
            Effect::new(
                0,
                Call::Clock {
                    source: "wall".into(),
                },
                json!({"ok": at_ms}),
            ),
            Effect::new(
                1,
                Call::Database {
                    sql: SQL.into(),
                    params: vec![json!(code)],
                },
                json!({"ok": [{"code": code, "discount": discount}]}),
            ),
        ];
        let mut capture = capture_with(input, effects, Value::Null);
        capture.id = CaptureId::try_from(id.to_owned()).unwrap();
        capture.captured_at_ms = at_ms;
        if discount.is_null() {
            capture.label = Label::Failure;
            capture.target.outcome.status = 500;
            capture.target.outcome.error = Some(ErrorIdentity {
                error_type: "panic".into(),
                frame: "src/checkout.rs:40".into(),
                route: "GET /x".into(),
                message: "discount is null".into(),
            });
        }
        capture
    }

    /// Newest first, like the sink returns them.
    fn coupons() -> Vec<Capture> {
        vec![
            coupon("f-2", 40, "LEGACY", &Value::Null, &mask('b')),
            coupon("s-2", 30, "SAVE20", &json!(20), &mask('c')),
            coupon("f-1", 20, "LEGACY", &Value::Null, &mask('a')),
            coupon("s-1", 10, "SAVE10", &json!(10), &mask('d')),
        ]
    }

    fn identity(captures: &[Capture]) -> String {
        captures[0].target.outcome.error.as_ref().unwrap().key()
    }

    fn fields(diff: &Diff) -> Vec<&str> {
        diff.differences.iter().map(|d| d.field.as_str()).collect()
    }

    #[test]
    fn a_failure_diff_lists_input_then_discount_first_among_effects() {
        let captures = coupons();
        let diff = diff_failure(&captures[2], &captures).unwrap();
        assert_eq!(diff.successes, ["s-2"]);
        let fields = fields(&diff);
        let first_effect = fields.iter().position(|f| f.starts_with("effect")).unwrap();
        assert_eq!(
            fields[..first_effect],
            ["input.body.code", "input.body.email"]
        );
        assert_eq!(fields[first_effect], DISCOUNT);
        let discount = &diff.differences[first_effect];
        assert_eq!(
            (discount.failure.clone(), discount.success.clone()),
            (Some(Value::Null), Some(json!(20)))
        );
        // Redacted fields show as different without their values.
        let email = &diff.differences[1];
        assert_eq!(email.failure, Some(json!("<redacted>")));
        assert_eq!(email.success, Some(json!("<redacted>")));
        assert!(!serde_json::to_string(&diff).unwrap().contains("redacted-"));
        assert!(!fields.iter().any(|f| f.contains("clock:")), "{fields:?}");
    }

    #[test]
    fn an_identity_diff_ranks_the_changed_type_first() {
        let captures = coupons();
        let diff = diff_identity(&identity(&captures), &captures).unwrap();
        assert_eq!(
            (diff.failures.clone(), diff.successes.clone()),
            (
                vec!["f-2".to_owned(), "f-1".to_owned()],
                vec!["s-2".to_owned(), "s-1".to_owned()]
            )
        );
        assert_eq!(diff.differences[0].field, DISCOUNT);
        assert_eq!(diff.differences[0].failure, Some(Value::Null));
        assert_eq!(diff.differences[0].success, Some(json!(20)));
        let fields = fields(&diff);
        assert!(fields.contains(&"input.body.code"), "{fields:?}");
        // Masks are per process, so the two failures do not share an email.
        assert!(!fields.contains(&"input.body.email"), "{fields:?}");
    }

    #[test]
    fn an_effect_on_one_side_is_one_difference() {
        let mut captures = coupons();
        // Only s-2 remains as a success, so it is the closest.
        captures.remove(3);
        let set = Call::Cache {
            command: "SET".into(),
            args: vec![json!("k"), json!(1)],
        };
        captures[1]
            .target
            .effects
            .push(Effect::new(2, set, json!({"ok": "OK"})));
        let diff = diff_failure(&captures[2], &captures).unwrap();
        let cache: Vec<&Difference> = diff
            .differences
            .iter()
            .filter(|d| d.field.contains("cache"))
            .collect();
        assert_eq!(cache.len(), 1);
        assert_eq!(
            (cache[0].field.as_str(), cache[0].failure.clone()),
            ("effect cache SET", None)
        );
    }

    #[test]
    fn the_closest_path_wins_and_a_tie_goes_to_the_newest() {
        let mut captures = coupons();
        let get = Call::Cache {
            command: "GET".into(),
            args: vec![],
        };
        captures[1]
            .target
            .effects
            .push(Effect::new(2, get, Value::Null));
        assert_eq!(
            closest_success(&captures[2], &captures)
                .unwrap()
                .id
                .as_str(),
            "s-1"
        );
        captures[1].target.effects.pop();
        assert_eq!(
            closest_success(&captures[2], &captures)
                .unwrap()
                .id
                .as_str(),
            "s-2"
        );
        let path = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            edit_distance(&path(&["a", "b", "c"]), &path(&["a", "c", "d"])),
            2
        );
    }

    #[test]
    fn missing_sides_are_clear_errors() {
        let mut captures = coupons();
        assert_eq!(
            diff_failure(&captures[1], &captures),
            Err(DiffError::NotFailure("s-2".into()))
        );
        assert_eq!(
            diff_identity("0123456789abcdef", &captures),
            Err(DiffError::NoFailure("0123456789abcdef".into()))
        );
        captures.retain(|c| c.label == Label::Failure);
        let none = Err(DiffError::NoSuccess("GET /x".into()));
        assert_eq!(diff_failure(&captures[0], &captures), none);
        assert_eq!(diff_identity(&identity(&captures), &captures), none);
        let message = DiffError::NoSuccess("GET /x".into()).to_string();
        assert!(message.contains("reproit want <request-id>"), "{message}");
    }

    #[test]
    fn diff_lines_hold_at_their_boundary() {
        let wide = |count: usize, offset: u64| {
            let body: Map<String, Value> = (0..count)
                .map(|i| (format!("f{i:03}"), json!(i as u64 + offset)))
                .collect();
            let mut capture = coupons().remove(3);
            capture.target.input = http_input("POST", "/checkout", Value::Object(body));
            capture
        };
        for (count, omitted) in [(DIFF_LINES, 0), (DIFF_LINES + 5, 5)] {
            let mut failure = wide(count, 1);
            failure.label = Label::Failure;
            let diff = diff_failure(&failure, &[wide(count, 0)]).unwrap();
            assert_eq!(
                (diff.differences.len(), diff.omitted),
                (DIFF_LINES, omitted)
            );
        }
    }

    #[test]
    fn diff_leaves_hold_at_their_boundary() {
        for (count, kept) in [(DIFF_LEAVES, DIFF_LEAVES), (DIFF_LEAVES + 1, DIFF_LEAVES)] {
            let mut out = Vec::new();
            walk("$", &json!(vec![0; count]), &mut out);
            assert_eq!(out.len(), kept);
            assert_eq!(out.last().unwrap().0, format!("$[{}]", DIFF_LEAVES - 1));
        }
    }

    #[test]
    fn diff_captures_hold_at_their_boundary() {
        for (count, kept) in [
            (DIFF_CAPTURES, DIFF_CAPTURES),
            (DIFF_CAPTURES + 1, DIFF_CAPTURES),
        ] {
            let mut captures = vec![coupons().remove(0)];
            captures.extend((0..count).map(|_| coupons().remove(1)));
            let diff = diff_identity(&identity(&captures), &captures).unwrap();
            assert_eq!(diff.successes.len(), kept);
        }
    }
}
