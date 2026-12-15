//! Record-time redaction of secrets, before a capture is sealed. It changes only values that
//! never enter a call key and that replay does not need byte for byte: outbound HTTP call
//! headers, and HTTP reply headers and bodies. The inbound request stays exact, because replay
//! sends it to the app again: a masked `authorization` header or `password` field makes the
//! app answer 401, and replay would then report `fixed` for a bug it never ran. HTTP call
//! bodies, Postgres params, Redis args, and wire bytes stay unchanged, because call keys and
//! drivers depend on them. Encryption protects all of these.

use regex::Regex;
use reproit_record::{Body, Call, Capture, Effect, Reply};
use serde_json::Value;

const MASK: &str = "[REDACTED]";

const HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
    "x-api-key",
    "x-auth-token",
    "x-csrf-token",
    "x-amz-security-token",
];

const FIELDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "credential",
    "authorization",
    "cardnumber",
    "cvv",
    "ssn",
];

/// Patterns for secrets in free text, with what replaces each match.
const PATTERNS: &[(&str, &str)] = &[
    (r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----", MASK),
    (r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]+", "Bearer [REDACTED]"),
    (r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*", MASK),
    (r"\bAKIA[0-9A-Z]{16}\b", MASK),
    (r"\bsk(?:_live_|-)[A-Za-z0-9_-]{8,}", MASK),
];

/// Removes secrets from a capture.
#[derive(Clone, Debug)]
pub struct Redactor {
    headers: Vec<String>,
    fields: Vec<String>,
    patterns: Vec<(Regex, &'static str)>,
}

fn field_form(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '-' | '_' | '.')).flat_map(char::to_lowercase).collect()
}

impl Redactor {
    /// # Panics
    /// Never: the built-in patterns are fixed and valid.
    #[must_use]
    pub fn new(extra_headers: &[String], extra_fields: &[String]) -> Self {
        let headers = HEADERS.iter().map(|h| (*h).to_owned());
        let headers = headers.chain(extra_headers.iter().map(|h| h.to_ascii_lowercase()));
        let fields = FIELDS.iter().map(|f| (*f).to_owned());
        let fields = fields.chain(extra_fields.iter().map(|f| field_form(f)));
        let patterns = PATTERNS
            .iter()
            .map(|(re, with)| (Regex::new(re).expect("built-in pattern"), *with))
            .collect();
        Self {
            headers: headers.collect(),
            fields: fields.filter(|f| !f.is_empty()).collect(),
            patterns,
        }
    }

    pub fn redact(&self, capture: &mut Capture) {
        let effects = capture.effects.iter_mut();
        for effect in effects.chain(&mut capture.boot).chain(&mut capture.support) {
            self.effect(effect);
        }
    }

    fn effect(&self, effect: &mut Effect) {
        if let Call::Http { headers, .. } = &mut effect.call {
            self.headers(headers);
        }
        if let Reply::Http { headers, body, .. } = &mut effect.reply {
            self.headers(headers);
            self.body(body);
        }
    }

    fn headers(&self, headers: &mut [(String, String)]) {
        for (name, value) in headers {
            if self.headers.iter().any(|h| h.eq_ignore_ascii_case(name)) {
                MASK.clone_into(value);
            } else {
                self.text(value);
            }
        }
    }

    fn body(&self, body: &mut Body) {
        let Body::Text(text) = body else { return };
        if let Ok(mut json) = serde_json::from_str::<Value>(text)
            && self.json(&mut json)
            && let Ok(redacted) = serde_json::to_string(&json)
        {
            *text = redacted;
        }
        self.text(text);
    }

    /// Masks blocked fields in place. Returns whether anything changed.
    fn json(&self, value: &mut Value) -> bool {
        match value {
            Value::Object(map) => {
                let mut changed = false;
                for (key, value) in map.iter_mut() {
                    let form = field_form(key);
                    if self.fields.iter().any(|f| form.contains(f.as_str())) {
                        changed |= *value != Value::String(MASK.to_owned());
                        *value = Value::String(MASK.to_owned());
                    } else {
                        changed |= self.json(value);
                    }
                }
                changed
            }
            Value::Array(items) => items.iter_mut().fold(false, |acc, v| self.json(v) | acc),
            _ => false,
        }
    }

    /// Masks the secret patterns in free text, for example in a failure notice.
    pub fn text(&self, text: &mut String) {
        for (re, with) in &self.patterns {
            if re.is_match(text) {
                *text = re.replace_all(text, *with).into_owned();
            }
        }
    }
}
