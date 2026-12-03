//! How replay reads a recorded mask against a live value: the one rule for
//! compare, the call matcher, and seeded replay.
//!
//! Redaction turns a card number that is a JSON number into a string mask
//! (decision 179). A millisecond time has 13 digits and passes the Luhn
//! check 1 time in 10, so an app that returns `Date.now()` gets a string
//! mask in the recording and a number in replay. The type change is part of
//! the redaction, not of the app, so it is not a difference.

use std::borrow::Cow;

use serde_json::Value;

use super::json_text::masked_text_matches;
use super::{Redactor, is_masked, pii};

/// Deeper values are not read for masks, so the work stays bounded. It is
/// the nesting limit of `serde_json`, so a value that came in as JSON is
/// read in full.
const MASK_DEPTH: usize = 128;

/// True when `recorded` is a mask and `live` is a value that redaction
/// masks to it. A live string is read as it is. A live number is read as
/// the digits that redaction masks: only a card number by the owner's rule
/// is masked as a number. With `masker` (the key that made the masks), the
/// mask of the live value must be the recorded mask. Without it, a mask
/// hides its value, so any such live value matches (decision 158).
pub fn matches_mask(recorded: &Value, live: &Value, masker: Option<&Redactor>) -> bool {
    let Some(mask) = recorded.as_str().filter(|mask| is_masked(mask)) else {
        return false;
    };
    let text = match live {
        Value::String(text) => Cow::Borrowed(text.as_str()),
        Value::Number(number) => match pii::card_number(number) {
            Some(digits) => Cow::Owned(digits),
            None => return false,
        },
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => return false,
    };
    masker.is_none_or(|masker| masker.mask(&text) == mask)
}

/// `live` with the recorded value at each place where `recorded` holds a
/// mask that `matches_mask` accepts, or JSON text whose masks match
/// (decision 180). The matcher takes a recorded call when the live call
/// with these values gives the recorded call key, so all other values must
/// still be equal. `None` when no place matched, so the caller makes no new
/// call key.
pub fn with_recorded_masks(recorded: &Value, live: &Value) -> Option<Value> {
    // The matcher asks this for each recorded call of the same kind, so a
    // recording with no mask costs one scan and no copy.
    if !holds_mask(recorded, 0) {
        return None;
    }
    let mut taken = false;
    let adopted = adopt(recorded, live, 0, &mut taken);
    taken.then_some(adopted)
}

/// True when a string within `MASK_DEPTH` levels holds the word that every
/// mask holds.
fn holds_mask(value: &Value, depth: usize) -> bool {
    match value {
        Value::String(text) => text.contains("redacted"),
        _ if depth >= MASK_DEPTH => false,
        Value::Array(items) => items.iter().any(|item| holds_mask(item, depth + 1)),
        Value::Object(map) => map.values().any(|item| holds_mask(item, depth + 1)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn adopt(recorded: &Value, live: &Value, depth: usize, taken: &mut bool) -> Value {
    let text_matches = |recorded: &Value, live: &Value| match (recorded, live) {
        (Value::String(recorded), Value::String(live)) => masked_text_matches(recorded, live),
        _ => false,
    };
    if matches_mask(recorded, live, None) || text_matches(recorded, live) {
        *taken = true;
        return recorded.clone();
    }
    if depth >= MASK_DEPTH {
        return live.clone();
    }
    match (recorded, live) {
        (Value::Object(masks), Value::Object(values)) => {
            let each = values.iter().map(|(key, value)| {
                let value = match masks.get(key) {
                    Some(mask) => adopt(mask, value, depth + 1, taken),
                    None => value.clone(),
                };
                (key.clone(), value)
            });
            Value::Object(each.collect())
        }
        (Value::Array(masks), Value::Array(values)) if masks.len() == values.len() => {
            let each = masks.iter().zip(values);
            Value::Array(each.map(|(m, v)| adopt(m, v, depth + 1, taken)).collect())
        }
        _ => live.clone(),
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::config::Redact;
    use serde_json::json;

    use super::*;

    /// A millisecond time that passes the Luhn check, as in the sdk-ts
    /// failure, and the next time after it that also passes.
    const STAMP: u64 = 1_796_315_793_713;
    const LATER: u64 = 1_796_315_793_721;

    fn keyed() -> Redactor {
        let key = crate::redact::checked_key(&[5; 32]).unwrap();
        Redactor::with_key(Redact::default(), key)
    }

    #[test]
    fn a_masked_time_matches_the_same_time_as_a_number_or_a_string() {
        let masker = keyed();
        let mask = json!(masker.mask(&STAMP.to_string()));
        for live in [json!(STAMP), json!(STAMP.to_string())] {
            assert!(matches_mask(&mask, &live, Some(&masker)), "{live}");
            assert!(matches_mask(&mask, &live, None), "{live}");
        }
        // With the key, another time is a change, a card or not.
        for live in [json!(LATER), json!(LATER.to_string()), json!(STAMP + 1)] {
            assert!(!matches_mask(&mask, &live, Some(&masker)), "{live}");
        }
        // Without the key, the mask hides its value: any card number matches.
        assert!(matches_mask(&mask, &json!(LATER), None));
        // Redaction never masks a number that is not a card, nor a bool.
        for live in [json!(STAMP + 1), json!(7), json!(true), json!(null)] {
            assert!(!matches_mask(&mask, &live, None), "{live}");
        }
        assert!(!matches_mask(&json!(STAMP), &json!(STAMP), None));
    }

    #[test]
    fn masks_are_taken_only_where_they_match() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let recorded = json!({"at": mask, "items": [mask, 1], "n": 1});
        let live = json!({"at": STAMP, "items": ["now", 2], "n": 1, "extra": true});
        let want = json!({"at": mask, "items": [mask, 2], "n": 1, "extra": true});
        assert_eq!(with_recorded_masks(&recorded, &live), Some(want));
        let text = format!(r#"{{"at":"{mask}"}}"#);
        let live_text = format!(r#"{{"at":{STAMP}}}"#);
        let adopted = with_recorded_masks(&json!([text]), &json!([live_text]));
        assert_eq!(adopted, Some(json!([text])));
        assert_eq!(
            with_recorded_masks(&json!({"n": 1}), &json!({"n": 2})),
            None
        );
    }

    #[test]
    fn the_depth_limit_holds_at_and_beyond_the_boundary() {
        let mask = json!("redacted-0123456789abcdef0123456789abcdef");
        let nest = |depth: usize, inner: Value| (0..depth).fold(inner, |v, _| json!([v]));
        let at = nest(MASK_DEPTH, mask.clone());
        let live = nest(MASK_DEPTH, json!(STAMP));
        assert_eq!(with_recorded_masks(&at, &live), Some(at));
        let beyond = nest(MASK_DEPTH + 1, mask);
        let live = nest(MASK_DEPTH + 1, json!(STAMP));
        assert_eq!(with_recorded_masks(&beyond, &live), None);
    }
}
