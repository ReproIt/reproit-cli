//! How replay reads a recorded mask against a live value: the one rule for
//! compare, the call matcher, and seeded replay. A card number that is a
//! JSON number becomes a string mask (decision 179), and a millisecond time
//! can pass the Luhn check, so a type change from a mask is no difference.

use std::borrow::Cow;

use serde_json::Value;

use super::defaults::is_plain;
use super::json_text::masked_text_matches;
use super::mask::mask_spans;
use super::{Redactor, is_card_value, is_masked, pii, subject_form};

/// Deeper values are not read for masks. It is the nesting limit of
/// `serde_json`, so a value that came in as JSON is read in full.
const MASK_DEPTH: usize = 128;

/// True when `recorded` is a mask and `live` is a string, or a card number
/// as a JSON number, that redaction masks to it. Without `masker` (the key
/// that made the masks) any such live value matches (decision 158).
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
    // A subject's mask is of its subject form (decision 221).
    let masks = |masker: &Redactor| [masker.mask(&text), masker.mask(&subject_form(&text))];
    masker.is_none_or(|masker| masks(masker).iter().any(|made| made == mask))
}

/// How compare reads a recorded value against a replayed one that differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskRead {
    Same,
    /// A mask that no key can check against the value: the same, with a note.
    Unread,
    Differs,
}

/// Compare's rule for a recorded mask (decision 244). With `masker` the mask
/// of the replayed value must be the recorded one. Without it, a kept check
/// still sees a change: another mask, or a value that redaction leaves raw,
/// differs. Only a value that the app made from masks, or a card number,
/// which a rule masks, cannot be read.
pub fn read_mask(recorded: &Value, live: &Value, masker: Option<&Redactor>) -> MaskRead {
    if !recorded.as_str().is_some_and(is_masked) {
        return MaskRead::Differs;
    }
    if recorded == live || (masker.is_some() && matches_mask(recorded, live, masker)) {
        return MaskRead::Same;
    }
    let unread = match (live, masker) {
        (Value::String(text), Some(_)) => !is_masked(text) && !mask_spans(text).is_empty(),
        (Value::String(text), None) if is_masked(text) => false,
        (live, None) if is_card_value(live) => true,
        (Value::String(text), None) => !is_plain(text),
        _ => false,
    };
    if unread {
        MaskRead::Unread
    } else {
        MaskRead::Differs
    }
}

/// `live` with the recorded value at each place where `recorded` holds a
/// mask that `matches_mask` accepts, or JSON text whose masks match
/// (decision 180). `None` when no place matched.
pub fn with_recorded_masks(recorded: &Value, live: &Value) -> Option<Value> {
    // A recording with no mask costs one scan and no copy.
    if !holds_mask(recorded, 0) {
        return None;
    }
    let mut taken = false;
    let adopted = adopt(recorded, live, 0, &mut taken);
    taken.then_some(adopted)
}

/// True when `live` text, masked by the replay rules, is `recorded` with any
/// mask in place of each mask: an app constant that redaction masked, such
/// as an email in the SQL text of a startup migration (decision 241).
pub fn masked_free_text_matches(recorded: &str, live: &str, rules: &Redactor) -> bool {
    let shape = |text: &str| {
        let mut parts = text.split(super::mask::MASK_PREFIX);
        let head = parts.next().unwrap_or_default().to_owned();
        parts.fold(head, |shaped, part| {
            let hex = part.len()
                - part
                    .trim_start_matches(|c: char| c.is_ascii_hexdigit())
                    .len();
            let rest = if hex == super::mask::MASK_HEX_CHARS {
                &part[hex..]
            } else {
                part
            };
            format!("{shaped}{}{rest}", super::mask::MASK_PREFIX)
        })
    };
    recorded != live
        && recorded.contains(super::mask::MASK_PREFIX)
        && shape(recorded) == shape(&rules.masked_text(live))
}

/// True when a string within `MASK_DEPTH` levels holds `redacted`.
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
    let texts = recorded.as_str().zip(live.as_str());
    let text_matches =
        || texts.is_some_and(|(recorded, live)| masked_text_matches(recorded, live, &|_, _| true));
    if matches_mask(recorded, live, None) || text_matches() {
        *taken = true;
        return recorded.clone();
    }
    if depth >= MASK_DEPTH {
        return live.clone();
    }
    match (recorded, live) {
        (Value::Object(masks), Value::Object(values)) => {
            let each = values.iter().map(|(key, value)| {
                let adopted = (masks.get(key)).map(|mask| adopt(mask, value, depth + 1, taken));
                (key.clone(), adopted.unwrap_or_else(|| value.clone()))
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
        let key = crate::redact::checked_key(&[5; 32]).ok();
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

    /// Decision 241: a seed email in a migration is masked in the recording
    /// and raw in replay. Only a value that redaction masks may differ.
    #[test]
    fn a_mask_in_free_text_matches_the_constant_that_it_hides() {
        let masker = keyed();
        let sql = |email: &str| format!("INSERT INTO users VALUES (1, '{email}')");
        let recorded = sql(&masker.mask("admin@example.com"));
        let rules = Redactor::new(Redact::default());
        assert!(masked_free_text_matches(
            &recorded,
            &sql("admin@example.com"),
            &rules
        ));
        assert!(masked_free_text_matches(
            &recorded,
            &sql("ops@example.org"),
            &rules
        ));
        assert!(!masked_free_text_matches(&recorded, &sql("admin"), &rules));
        let other = recorded.replace("users", "admins");
        assert!(!masked_free_text_matches(
            &other,
            &sql("admin@example.com"),
            &rules
        ));
    }

    /// A subject is masked in its subject form (decision 221), so the raw
    /// name that the app makes again matches the mask.
    #[test]
    fn a_subject_mask_matches_its_raw_text() {
        let masker = keyed();
        let mask = json!(masker.mask("jane doe"));
        for live in ["jane doe", "Jane  Doe", " JANE DOE "] {
            assert!(matches_mask(&mask, &json!(live), Some(&masker)), "{live}");
        }
        assert!(!matches_mask(&mask, &json!("Jane Roe"), Some(&masker)));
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
