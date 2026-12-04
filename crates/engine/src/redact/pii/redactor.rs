//! Collects the personal data that the detector finds into `Secrets`, so
//! that the scrub of the capture or of a journal record replaces it.

use reproit_record::{Body, Call, Capture, Input, Outcome};
use serde_json::Value;

use super::{Kind, card_number, find, url_text};
use crate::redact::{Redactor, Secrets, is_masked, mask_hex};

impl Redactor {
    /// Adds the personal data in each string of `capture` that the scrub
    /// reaches.
    pub(in crate::redact) fn pii_capture(&self, capture: &Capture, secrets: &mut Secrets) {
        for operation in capture.operations() {
            self.pii_text(&operation.name, secrets);
            self.pii_input(&operation.input, secrets);
            self.pii_outcome(&operation.outcome, secrets);
            for effect in &operation.effects {
                self.pii_effect(&effect.call, &effect.result, secrets);
            }
        }
        self.pii_outcome(&capture.expected, secrets);
    }

    pub(in crate::redact) fn pii_input(&self, input: &Input, secrets: &mut Secrets) {
        match input {
            Input::Http {
                path,
                headers,
                body,
                ..
            } => {
                self.pii_text(path, secrets);
                self.pii_parts(headers, body, secrets);
            }
            Input::Job { message } => self.pii_json(message, secrets),
            Input::Startup {} | Input::Task {} | Input::Cron { .. } => {}
        }
    }

    pub(in crate::redact) fn pii_outcome(&self, outcome: &Outcome, secrets: &mut Secrets) {
        self.pii_parts(&outcome.headers, &outcome.body, secrets);
        if let Some(error) = &outcome.error {
            self.pii_text(&error.message, secrets);
        }
    }

    /// The call and its result. A clock or random result is never changed,
    /// and a crypto call holds only digests.
    pub(in crate::redact) fn pii_effect(&self, call: &Call, result: &Value, secrets: &mut Secrets) {
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                self.pii_text(url, secrets);
                self.pii_parts(headers, body, secrets);
            }
            Call::Database { sql, params, .. } => {
                self.pii_text(sql, secrets);
                for param in params {
                    self.pii_json(param, secrets);
                }
            }
            Call::Cache { args, .. } => args.iter().for_each(|arg| self.pii_json(arg, secrets)),
            Call::Clock { .. } | Call::Random { .. } => return,
            Call::Timer { .. } | Call::Env { .. } | Call::Crypto { .. } | Call::Spawn { .. } => {}
        }
        self.pii_json(result, secrets);
    }

    fn pii_parts(&self, headers: &[(String, String)], body: &Body, secrets: &mut Secrets) {
        for (_, value) in headers {
            self.pii_text(value, secrets);
        }
        match body {
            Body::Json { value } => self.pii_json(value, secrets),
            Body::Text { text } => self.pii_text(text, secrets),
            Body::Empty | Body::Base64 { .. } | Body::Digest { .. } => {}
        }
    }

    /// Each string of `value`. Keys are names, which the scrub keeps.
    pub(in crate::redact) fn pii_json(&self, value: &Value, secrets: &mut Secrets) {
        match value {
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
        let known = secrets.pii.contains(value);
        if known || is_masked(value) || secrets.random.contains(value) {
            return;
        }
        secrets.add(value, false);
        secrets.pii.insert(value.to_owned());
        let mask = self.mask(value);
        secrets.subjects.extend(mask_hex(&mask).map(str::to_owned));
    }

    /// Replaces the personal data in each string of `value` with its mask,
    /// as the capture holds it, so record and replay digest the same claims.
    pub(in crate::redact) fn mask_pii(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                for found in find(text).iter().rev() {
                    let raw = &text[found.span.clone()];
                    let mask = match found.kind {
                        Kind::EncodedEmail => self.mask(&url_text(raw)).replace('@', "%40"),
                        Kind::Email | Kind::Phone | Kind::Ssn | Kind::Card => self.mask(raw),
                    };
                    text.replace_range(found.span.clone(), &mask);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_pii(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.mask_pii(item)),
            Value::Number(number) => {
                if let Some(text) = card_number(number) {
                    *value = Value::String(self.mask(&text));
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }
}
