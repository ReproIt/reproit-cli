//! Collects the personal data that the detector finds into `Secrets` for the
//! scrub.

use reproit_record::{Call, Capture, EffectKind, Outcome};
use serde_json::Value;

use super::{Kind, card_number, find, holds_no_card, url_text};
use crate::redact::scrub::{Part, call_parts, input_parts, message_parts};
use crate::redact::{Redactor, Secrets, each_card_leaf, is_masked, mask_hex};

impl Redactor {
    pub(in crate::redact) fn pii_capture(&self, capture: &mut Capture, secrets: &mut Secrets) {
        for operation in capture.operations_mut() {
            self.pii_text(&operation.name, secrets);
            let input = &mut operation.input;
            input_parts(input, &mut |part| self.pii_part(part, secrets));
            self.pii_outcome(&mut operation.outcome, secrets);
            for effect in &mut operation.effects {
                effect.parts_mut(|call, result| self.pii_effect(call, result, secrets));
            }
        }
        self.pii_outcome(&mut capture.expected, secrets);
    }

    pub(in crate::redact) fn pii_part(&self, part: Part, secrets: &mut Secrets) {
        match part {
            Part::Text(text) | Part::Sql(text) => self.pii_text(text, secrets),
            Part::Json(value) => self.pii_json(value, secrets),
        }
    }

    pub(in crate::redact) fn pii_outcome(&self, outcome: &mut Outcome, secrets: &mut Secrets) {
        let (headers, body) = (&mut outcome.headers, &mut outcome.body);
        message_parts(headers, body, &mut |part| self.pii_part(part, secrets));
        if let Some(error) = &outcome.error {
            self.pii_text(&error.message, secrets);
        }
    }

    /// A clock or random result is never changed.
    pub(in crate::redact) fn pii_effect(
        &self,
        call: &mut Call,
        result: &Value,
        secrets: &mut Secrets,
    ) {
        if !matches!(call.kind(), EffectKind::Random | EffectKind::Clock) {
            call_parts(call, &mut |part| self.pii_part(part, secrets));
            self.pii_json(result, secrets);
        }
    }

    /// Keys are names, which the scrub keeps. A typed date, time, bytes, or
    /// ID holds no card (decision 249).
    pub(in crate::redact) fn pii_json(&self, value: &Value, secrets: &mut Secrets) {
        match value {
            Value::Object(_) if holds_no_card(value) => {}
            Value::String(text) => self.pii_text(text, secrets),
            Value::Array(items) => items.iter().for_each(|item| self.pii_json(item, secrets)),
            Value::Object(map) => map.values().for_each(|item| self.pii_json(item, secrets)),
            // A card can be a JSON number (trial 11). Its digits are the
            // secret, so the number gets the mask that its text gets.
            Value::Number(number) => {
                if let Some(text) = card_number(number) {
                    self.pii_value(&text, secrets);
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }

    /// Each match in `text`, also in URL-encoded form. An encoded phone
    /// number or card gets the mask of its value (`normal_form`), and an
    /// encoded email the mask of its value, encoded as the text has it.
    pub(in crate::redact) fn pii_text(&self, text: &str, secrets: &mut Secrets) {
        for found in find(text) {
            let Some(raw) = text.get(found.span) else {
                continue;
            };
            match found.kind {
                Kind::EncodedEmail => {
                    let value = url_text(raw);
                    if !is_masked(&value) {
                        self.pii_value(&value, secrets);
                        let mask = self.mask(&value).replace('@', "%40");
                        secrets.aliases.insert(raw.to_owned(), mask);
                    }
                }
                Kind::Email | Kind::Phone | Kind::Ssn | Kind::Card => self.pii_value(raw, secrets),
            }
        }
    }

    /// Masked identities are subjects, as field rule masks are (decision 168).
    fn pii_value(&self, value: &str, secrets: &mut Secrets) {
        // A value found before has its subject already: no new HMAC.
        let known = secrets.pii.contains_key(value);
        if known || is_masked(value) || secrets.random.contains(value) {
            return;
        }
        secrets.add(value, false);
        let mask = self.mask(value);
        secrets.subjects.extend(mask_hex(&mask).map(str::to_owned));
        secrets.pii.insert(value.to_owned(), mask);
    }

    /// Replaces the personal data in each string of `value` with its mask,
    /// as the capture holds it, so record and replay digest the same claims.
    pub(in crate::redact) fn mask_pii(&self, value: &mut Value) {
        each_card_leaf(value, &mut |leaf| match leaf {
            Value::String(text) => {
                self.mask_pii_text(text);
            }
            Value::Number(number) => {
                if let Some(text) = card_number(number) {
                    *leaf = Value::String(self.mask(&text));
                }
            }
            _ => {}
        });
    }

    /// `mask_pii` for one text. Returns the number of matches it masked.
    pub(in crate::redact) fn mask_pii_text(&self, text: &mut String) -> usize {
        let found = find(text);
        for found in found.iter().rev() {
            let raw = &text[found.span.clone()];
            let mask = match found.kind {
                Kind::EncodedEmail => self.mask(&url_text(raw)).replace('@', "%40"),
                Kind::Email | Kind::Phone | Kind::Ssn | Kind::Card => self.mask(raw),
            };
            text.replace_range(found.span.clone(), &mask);
        }
        found.len()
    }
}
