//! Redaction of a capture that a person or an agent reads. Record time keeps some parts exact,
//! because replay needs them and encryption covers them. Shown text has no such cover.

use std::collections::{BTreeSet, HashSet};

use regex::Regex;
use reproit_record::{Body, Call, Capture};
use serde_json::Value;

use super::cookie::{blocked_header, is_cookie_field};
use super::encoded::encodings;
use super::pairs::mask_pairs;
use super::parts::{call_headers, each_part, in_json_text};
use super::spread::{MIN_SPREAD, Spread};
use super::text::{is_pin, is_secret_name};
use super::{MASK, Redactor, blocked_fields, describes_token, field_form, is_redacted};

impl Redactor {
    /// Redacts `capture` with the present rules, also the inbound request that
    /// `[redact] inbound = false` keeps exact. Placeholders from record time stay as they are.
    /// The call keys change with their calls, so read them before. Returns the secrets that it
    /// found, for `mask_found`.
    ///
    /// # Panics
    /// When the OS random source fails.
    pub fn redact_shown(&self, capture: &mut Capture) -> BTreeSet<String> {
        let key = crate::try_random().expect("the OS random source failed");
        let text = serde_json::to_string(capture).unwrap_or_default();
        let placeholder = Regex::new("tok_[0-9a-f]{16}").expect("fixed pattern");
        let issued: BTreeSet<String> =
            placeholder.find_iter(&text).map(|found| found.as_str().to_owned()).collect();
        let error = capture.outcome.error.as_mut().map(|error| &mut error.kind);
        error.into_iter().chain(&mut capture.name).for_each(|text| self.text(text));
        let found = Self { inbound: true, ..self.clone() }.run(capture, key, issued);
        let (error, reason) = (&mut capture.outcome.error, &mut capture.outcome.capture_reason);
        let error = error.iter_mut().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
        error.flatten().chain(reason).for_each(|text| self.text(text));
        found
    }

    /// True when a value with this name is a secret: a blocked field, a password, a PIN, or a
    /// cookie.
    #[must_use]
    pub fn blocks(&self, name: &str) -> bool {
        is_secret_name(&self.fields, name) || is_cookie_field(name) || is_pin(name)
    }

    /// The value of the credential header `name` with each secret part rewritten by `with`. The
    /// auth scheme and the cookie names stay.
    #[must_use]
    pub fn credential_header(
        &self,
        name: &str,
        value: &str,
        mut with: impl FnMut(&str) -> String,
    ) -> String {
        blocked_header(&name.to_ascii_lowercase(), value, &mut with)
    }

    /// True for a number that stays under a name that `blocks` accepts, such as `token_count`.
    #[must_use]
    pub fn counts(&self, name: &str, value: &Value) -> bool {
        describes_token(&self.fields, name, value) && !field_form(name).ends_with("pwd")
    }

    /// Masks the blocked fields and the secret patterns in a JSON value that is shown, and adds the
    /// values of the fields to `found`. The value of a name in `extra` is a secret too.
    pub fn mask_value(
        &self,
        value: &mut Value,
        extra: &HashSet<String>,
        found: &mut BTreeSet<String>,
    ) {
        blocked_fields(&self.fields, value, &mut |secret| {
            found.insert(secret.to_owned());
            MASK.to_owned()
        });
        self.mask_names(value, extra, found);
        self.mask_strings(value);
    }

    /// Masks the secrets of a call that is shown, not replayed, such as a divergence: blocked
    /// headers, blocked JSON, query, and form fields, and secret patterns. Live calls are not
    /// redacted at record time, so this is the last step before a person or a log sees one.
    /// The key stays as it is, so the output still names the call.
    pub fn mask_call(&self, call: &mut Call) {
        for headers in call_headers(call) {
            for (name, value) in headers.iter_mut() {
                let name = name.to_ascii_lowercase();
                if self.headers.contains(&name) {
                    *value = blocked_header(&name, value, &mut |_| MASK.to_owned());
                } else {
                    self.text(value);
                }
            }
        }
        if let Call::Http { url, .. } = call {
            if let Some((path, query)) = url.split_once('?') {
                *url = format!("{path}?{}", mask_pairs(&self.fields, query, |_| MASK.into()));
            }
            self.text(url);
        }
        each_part(call, &mut |text| self.text(text), &mut |body| self.mask_body(body));
    }

    fn mask_body(&self, body: &mut Body) {
        let Body::Text(text) = body else { return };
        match serde_json::from_str::<Value>(text) {
            Ok(json) => {
                let mut masked = json.clone();
                self.mask_value(&mut masked, &HashSet::new(), &mut BTreeSet::new());
                if masked != json {
                    *text = masked.to_string();
                }
            }
            Err(_) => *text = mask_pairs(&self.fields, text, |_| MASK.into()),
        }
        self.text(text);
    }

    /// Masks each of the secrets `found` wherever `value` holds it, also encoded or in hex. A
    /// short one stays, because it matches unrelated text.
    pub fn mask_found(&self, value: &mut Value, found: &BTreeSet<String>) {
        let mut all = found.clone();
        for secret in found.iter().filter(|secret| secret.len() >= MIN_SPREAD) {
            all.extend(encodings(secret));
            all.insert(hex::encode(secret));
        }
        // A mask can stand where a list of secrets was.
        all.retain(|secret| !is_redacted(secret));
        let spread = Spread::new(all.iter());
        mask_scalars(value, &mut |scalar| match scalar {
            Value::String(text) => spread.apply(text, |_| MASK.to_owned()),
            Value::Number(n)
                if n.to_string().len() >= MIN_SPREAD && all.contains(&n.to_string()) =>
            {
                *scalar = MASK.into();
            }
            _ => {}
        });
    }

    /// Masks the texts and the numbers under each secret name.
    fn mask_names(
        &self,
        value: &mut Value,
        extra: &HashSet<String>,
        found: &mut BTreeSet<String>,
    ) -> bool {
        let mut changed = false;
        match value {
            Value::Object(map) => {
                for (name, value) in map.iter_mut() {
                    if self.counts(name, value) {
                        continue;
                    }
                    if self.blocks(name) || extra.contains(name) {
                        mask_scalars(value, &mut |scalar| {
                            let text = scalar.as_str().map_or(scalar.to_string(), str::to_owned);
                            if (scalar.is_number() || scalar.is_string()) && !text.is_empty() {
                                found.insert(text);
                                *scalar = MASK.into();
                                changed = true;
                            }
                        });
                    } else {
                        changed |= self.mask_names(value, extra, found);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    changed |= self.mask_names(item, extra, found);
                }
            }
            Value::String(text) => {
                return in_json_text(text, |inner| self.mask_names(inner, extra, found));
            }
            _ => {}
        }
        changed
    }

    /// Masks the patterns in each text and in each name of an object.
    fn mask_strings(&self, value: &mut Value) {
        match value {
            Value::String(text) => self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_strings(item)),
            Value::Object(map) => {
                let pairs = std::mem::take(map).into_iter().map(|(mut name, mut value)| {
                    self.patterns.replace(&self.fields, &mut name, |_| MASK.to_owned());
                    self.mask_strings(&mut value);
                    (name, value)
                });
                *map = pairs.collect();
            }
            _ => {}
        }
    }
}

/// Calls `with` on each value that holds no other value.
fn mask_scalars(value: &mut Value, with: &mut impl FnMut(&mut Value)) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| mask_scalars(item, with)),
        Value::Object(map) => map.values_mut().for_each(|item| mask_scalars(item, with)),
        scalar => with(scalar),
    }
}
