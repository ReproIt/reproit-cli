//! The masks of single values: by field name, by pattern, by shape, and by an equal secret elsewhere.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::ops::Deref;

use reproit_engine::{Hider, Redactor, is_redacted};
use serde_json::Value;

pub const MASK: &str = "[REDACTED]";
/// The shortest text that can be a session ID or an API key.
const MIN_TOKEN_CHARS: usize = 16;
/// The rules, and the secrets that they found in this capture. An echo of one of these is masked
/// too, wherever it is.
pub struct Masker<'a> {
    redactor: &'a Redactor,
    found: RefCell<BTreeSet<String>>,
}

impl Deref for Masker<'_> {
    type Target = Redactor;

    fn deref(&self) -> &Redactor {
        self.redactor
    }
}

impl<'a> Masker<'a> {
    pub fn new(redactor: &'a Redactor, found: BTreeSet<String>) -> Self {
        Self { redactor, found: RefCell::new(found) }
    }

    /// Masks the fields and patterns of a value, also inside a text that holds JSON.
    pub fn value(&self, value: &mut Value) {
        self.aliased(value, &HashSet::new());
    }

    /// Like `value`, where each name in `aliases` stands for a secret.
    pub fn aliased(&self, value: &mut Value, aliases: &HashSet<String>) {
        self.redactor.mask_value(value, aliases, &mut self.found.borrow_mut());
    }

    /// Masks a value whose column or field names a secret without a doubt.
    pub fn named(&self, value: &mut Value) {
        self.found.borrow_mut().insert(value.as_str().map_or(value.to_string(), str::to_owned));
        *value = MASK.into();
    }

    pub fn echoes(&self, value: &mut Value) {
        Hider::new(self.redactor, &self.found.borrow()).value(value);
    }

    pub fn into_found(self) -> BTreeSet<String> {
        self.found.into_inner()
    }
}

/// The claims that identify a session or a token. Their names hold no word of a secret.
const SESSION_CLAIMS: [&str; 6] =
    ["jti", "sid", "nonce", "session_id", "sessionId", "session_state"];

/// Masks the claims that `verify_auth` returned. A subject stays, because it is not a secret and it
/// says whose request it was.
pub fn mask_claims(claims: &mut Value, masker: &Masker) {
    masker.aliased(claims, &SESSION_CLAIMS.map(str::to_owned).into());
}

/// A long word with a digit or an upper case letter, which an email address or a slug is not.
fn is_token(text: &str) -> bool {
    text.len() >= MIN_TOKEN_CHARS
        && !text.contains(|c: char| c.is_whitespace() || c == '@')
        && !text.starts_with(['{', '['])
        && text.contains(|c: char| c.is_ascii_digit() || c.is_uppercase())
        && !is_redacted(text)
}

/// Masks each text that can be a session ID or a key.
pub fn mask_tokens(value: &mut Value) {
    match value {
        Value::String(text) => {
            if is_token(text) {
                MASK.clone_into(text);
            } else if let Ok(mut json @ (Value::Object(_) | Value::Array(_))) =
                serde_json::from_str(text)
            {
                mask_tokens(&mut json);
                *text = json.to_string();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_tokens),
        Value::Object(map) => {
            // Extended JSON of MongoDB: an object ID, a date, and the name of a collection.
            let plain = |name: &str| matches!(name, "$oid" | "$date" | "ns");
            map.iter_mut().filter(|(name, _)| !plain(name)).for_each(|(_, v)| mask_tokens(v));
        }
        _ => {}
    }
}

/// The words of a key, a message, or an expression.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
}

/// True when `text` is the name of a secret or mentions one, as `user:api_key:7` does.
pub fn names_secret(text: &str, redactor: &Redactor) -> bool {
    redactor.blocks(text) || words(text).any(|word| redactor.blocks(word))
}
