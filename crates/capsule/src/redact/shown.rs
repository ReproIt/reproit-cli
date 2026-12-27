//! Redaction of a capture that a person or an agent reads. Record time keeps some parts exact,
//! because replay needs them and encryption covers them. Shown text has no such cover.

use std::collections::{BTreeSet, HashSet};

use regex::Regex;
use reproit_record::Capture;
use serde_json::Value;

use super::cookie::is_cookie_field;
use super::text::is_secret_name;
use super::{MASK, Redactor, blocked_fields, describes_token, field_form, strings_mut};

impl Redactor {
    /// Redacts `capture` with the present rules, also the inbound request that
    /// `[redact] inbound = false` keeps exact. Placeholders from record time stay as they are.
    /// The call keys change with their calls, so read them before.
    ///
    /// # Panics
    /// When the OS random source fails.
    pub fn redact_shown(&self, capture: &mut Capture) {
        let key = crate::try_random().expect("the OS random source failed");
        let text = serde_json::to_string(capture).unwrap_or_default();
        let placeholder = Regex::new("tok_[0-9a-f]{16}").expect("fixed pattern");
        let issued: BTreeSet<String> =
            placeholder.find_iter(&text).map(|found| found.as_str().to_owned()).collect();
        Self { inbound: true, ..self.clone() }.run(capture, key, issued);
    }

    /// True when a value with this name is a secret: a blocked field, a password, or a cookie.
    #[must_use]
    pub fn blocks(&self, name: &str) -> bool {
        is_secret_name(&self.fields, name) || is_cookie_field(name)
    }

    /// True for a number that stays under a name that `blocks` accepts, such as `token_count`.
    #[must_use]
    pub fn counts(&self, name: &str, value: &Value) -> bool {
        describes_token(&self.fields, name, value) && !field_form(name).ends_with("pwd")
    }

    /// Masks the blocked fields and the secret patterns in a JSON value that is shown. The value
    /// of a name in `extra` is a secret too.
    pub fn mask_value(&self, value: &mut Value, extra: &HashSet<String>) {
        blocked_fields(&self.fields, value, &mut |_| MASK.to_owned());
        let secret_number = |name: &str, v: &Value| self.blocks(name) && !self.counts(name, v);
        mask_names(value, &|name| extra.contains(name) || self.blocks(name), &secret_number);
        strings_mut(value, &mut |text| self.text(text));
    }
}

/// Masks the texts under each name that `secret` accepts, and the number that `number` accepts.
fn mask_names(
    value: &mut Value,
    secret: &impl Fn(&str) -> bool,
    number: &impl Fn(&str, &Value) -> bool,
) {
    match value {
        Value::Object(map) => {
            for (name, value) in map.iter_mut() {
                if value.is_number() && number(name, value) {
                    *value = MASK.into();
                } else if secret(name) {
                    strings_mut(value, &mut |text| {
                        if !text.is_empty() {
                            MASK.clone_into(text);
                        }
                    });
                } else {
                    mask_names(value, secret, number);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                mask_names(item, secret, number);
            }
        }
        _ => {}
    }
}
