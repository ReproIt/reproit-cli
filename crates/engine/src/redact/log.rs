//! The lines of the app's own loggers (decision 257). The SDKs give each line
//! here before it is written: pino and winston lines, console output, and the
//! `tracing` fmt output. A line keeps its form, and only the values change:
//! secret and person fields by name (also `name=value` in text), field rules,
//! emails, phone numbers, SSNs, cards, known token formats, a URL password,
//! and the secrets that the journal already knows. Other text stays, because
//! a log must stay readable: default masking (decision 244) does not apply.
//! A mask is the capture's mask of the same value, so a log line leads to
//! its capture.

use std::collections::HashMap;
use std::ops::Range;

use reproit_record::config::AppLogs;
use reproit_record::effect::{CardField, beside_person, card_field, is_person_key};
use reproit_record::limits::BODY_BYTES;
use serde_json::Value;

use super::scrub::{Secrets, replace_all};
use super::{
    Redactor, TOKEN_PREFIXES, each_leaf, is_masked, is_secret, pii, secret_strings, shape,
    url_password,
};

/// A longer line is replaced with a notice of its size: its scan would cost
/// unbounded work, and unscanned text must not leave.
const LINE_BYTES: usize = 4 * BODY_BYTES;
/// A text with more than `MATCHES_PER_TEXT` matches gets more rounds.
const PII_ROUNDS: usize = 16;
/// The shortest token that a known prefix marks, as for environment values.
const TOKEN_CHARS: usize = 16;
/// The shortest token after `Bearer` or `Basic`.
const SCHEME_TOKEN_CHARS: usize = 8;

impl Redactor {
    /// `[redact] app_logs`.
    pub fn masks_app_logs(&self) -> bool {
        self.rules.app_logs == AppLogs::Mask
    }

    /// `line` with its personal data and secrets masked, or `None` when it
    /// needs no change. Most lines have no hit and cost one scan. A JSON
    /// object keeps its key order, and text keeps each byte that holds no
    /// secret. A line with ANSI colors loses them when it changes.
    pub fn mask_log(&self, line: &str) -> Option<String> {
        if line.len() > LINE_BYTES {
            let bytes = line.len();
            return Some(format!(
                "reproit: a log line of {bytes} bytes is over the mask limit\n"
            ));
        }
        let journaled = self
            .journaled
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (rule, known) = journaled.log_scan(line.as_bytes());
        drop(journaled);
        let words = !secret_words(line).is_empty();
        if !rule && known.is_empty() && !words && !pii::has_any(line.as_bytes()) {
            return None;
        }
        let body = line.trim_end_matches(['\r', '\n']);
        let plain = body.contains('\x1b').then(|| strip_ansi(body));
        let body = plain.as_deref().unwrap_or(body);
        let object = serde_json::from_str::<Value>(body)
            .ok()
            .filter(Value::is_object);
        let masked = if let Some(before) = object {
            let mut after = before.clone();
            self.mask_log_value(&mut after, known);
            write_back(body, &before, &after)
        } else {
            let mut value = Value::String(body.to_owned());
            self.mask_log_value(&mut value, known);
            value.as_str().unwrap_or_default().to_owned()
        };
        let end = &line[line.trim_end_matches(['\r', '\n']).len()..];
        (masked != body).then(|| format!("{masked}{end}"))
    }

    fn mask_log_value(&self, value: &mut Value, known: Vec<(String, String)>) {
        let mut secrets = Secrets::default();
        let mut named = |name: &str, found: &mut Value| self.mask_named(name, found, &mut secrets);
        secret_strings(value, None, false, &mut named);
        let mut subject = |found: &mut Value| {
            each_leaf(found, &mut |leaf| self.mask_subject(leaf, &mut secrets));
        };
        for path in &self.fields.any_depth {
            path.visit_mut(value, &mut subject);
        }
        each_leaf(value, &mut |leaf| {
            if let Value::String(text) = leaf {
                self.mask_log_text(text, &mut secrets);
            }
        });
        let mut pairs = secrets.into_scrub(self).everywhere;
        pairs.extend(known);
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        // A JSON number is no card here: a millisecond time passes the Luhn
        // check one time in ten, and pino writes one in each line. A card
        // number name still masks its number.
        self.mask_card_numbers(value);
        each_leaf(value, &mut |leaf| match leaf {
            Value::String(text) if text.len() > BODY_BYTES => {
                *text = format!("reproit: {} bytes over the mask limit", text.len());
            }
            Value::String(text) => {
                *text = replace_all(text, &pairs);
                for _ in 0..PII_ROUNDS {
                    if self.mask_pii_text(text) < pii::MATCHES_PER_TEXT {
                        break;
                    }
                }
            }
            _ => {}
        });
    }

    /// Masks each JSON number under a card number name.
    fn mask_card_numbers(&self, value: &mut Value) {
        match value {
            Value::Object(map) => map.iter_mut().for_each(|(key, child)| match child {
                Value::Number(number) if card_field(key) == Some(CardField::Number) => {
                    *child = Value::String(self.mask(&number.to_string()));
                }
                child => self.mask_card_numbers(child),
            }),
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.mask_card_numbers(item)),
            _ => {}
        }
    }

    /// Masks the value of each secret or person `name=value` (or `name:
    /// value`) pair in `text`, and each token that `secret_words` finds.
    fn mask_log_text(&self, text: &mut String, secrets: &mut Secrets) {
        let pairs = log_pairs(text);
        let person = beside_person(pairs.iter().map(|(name, _)| &text[name.clone()]));
        let card = pii::find(text).iter().any(|f| f.kind == pii::Kind::Card);
        let mut edits = Vec::new();
        for (name, value) in pairs {
            let (name, raw) = (&text[name], &text[value.clone()]);
            if raw.is_empty() || is_masked(raw) {
                continue;
            }
            let mut found = Value::String(raw.to_owned());
            if is_person_key(name, person) || self.fields.names(name) {
                self.mask_subject(&mut found, secrets);
            } else if is_secret(name, card) {
                self.mask_secret(&mut found, secrets);
            } else {
                continue;
            }
            edits.push((value, found.as_str().unwrap_or_default().to_owned()));
        }
        for word in secret_words(text) {
            secrets.add(&text[word.clone()], false);
            edits.push((word.clone(), self.mask(&text[word])));
        }
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut end = usize::MAX;
        for (range, mask) in edits {
            if range.end <= end {
                end = range.start;
                text.replace_range(range, &mask);
            }
        }
    }
}

/// The name and value ranges of each `name=value`, `name: value`, and
/// `"name": "value"` pair in `text`. A quoted value's range holds no quotes.
fn log_pairs(text: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let bytes = text.as_bytes();
    let name_byte = |b: u8| b.is_ascii_alphanumeric() || b"_-.[]".contains(&b);
    let mut pairs = Vec::new();
    for at in memchr::memchr2_iter(b'=', b':', bytes) {
        let quoted = at > 0 && bytes[at - 1] == b'"';
        let name_end = at - usize::from(quoted);
        let mut start = name_end;
        while start > 0 && name_byte(bytes[start - 1]) {
            start -= 1;
        }
        let mut from = at + 1;
        while bytes[at] == b':' && bytes.get(from) == Some(&b' ') {
            from += 1;
        }
        let value = if bytes.get(from) == Some(&b'"') {
            shape::string_end(bytes, from).map(|end| from + 1..end - 1)
        } else {
            let stop = |b: &u8| b.is_ascii_whitespace() || b",;&)}]\"".contains(b);
            let len = bytes[from..]
                .iter()
                .position(stop)
                .unwrap_or(bytes.len() - from);
            Some(from..from + len)
        };
        if let Some(value) = value.filter(|_| start < name_end) {
            pairs.push((start..name_end, value));
        }
    }
    pairs
}

/// The secrets in `text` that no name marks: a word with a known token
/// prefix, the token after `Bearer` or `Basic`, and the password of a URL.
fn secret_words(text: &str) -> Vec<Range<usize>> {
    let at = |part: &str| part.as_ptr() as usize - text.as_ptr() as usize;
    let mut found = Vec::new();
    let mut scheme = false;
    let token_char = |c: char| c.is_ascii_alphanumeric() || "_-.+/".contains(c);
    // A token, not a word of prose (`basic settings`): two of lower case,
    // upper case, and digits.
    let mixed = |word: &str| {
        let kinds = [
            u8::is_ascii_lowercase,
            u8::is_ascii_uppercase,
            u8::is_ascii_digit,
        ];
        kinds
            .iter()
            .filter(|kind| word.bytes().any(|b| kind(&b)))
            .count()
            >= 2
    };
    for word in text
        .split(|c: char| !token_char(c))
        .filter(|w| !w.is_empty())
    {
        let long = word.len() >= TOKEN_CHARS;
        let prefix = || {
            TOKEN_PREFIXES
                .split_whitespace()
                .any(|t| word.starts_with(t))
        };
        if (scheme && word.len() >= SCHEME_TOKEN_CHARS && mixed(word)) || (long && prefix()) {
            found.push(at(word)..at(word) + word.len());
        }
        scheme = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
    }
    let quote = |c: char| c.is_whitespace() || "\"'<>".contains(c);
    for url in text.split(quote).filter(|part| part.contains("://")) {
        if let Some(password) = url_password(url).filter(|p| !p.is_empty() && !is_masked(p)) {
            found.push(at(password)..at(password) + password.len());
        }
    }
    found
}

/// `json` with each string value that masking changed replaced in place, so
/// the keys keep their order. A change that is not one string for another
/// (a card number) writes the masked value whole.
fn write_back(json: &str, before: &Value, after: &Value) -> String {
    let mut changed = HashMap::new();
    let whole = || serde_json::to_string(after).unwrap_or_default();
    if !changes(before, after, &mut changed) {
        return whole();
    }
    let bytes = json.as_bytes();
    let (mut out, mut copied, mut at) = (String::with_capacity(json.len()), 0, 0);
    while let Some(start) = memchr::memchr(b'"', &bytes[at..]).map(|i| at + i) {
        let Some(end) = shape::string_end(bytes, start) else {
            return whole();
        };
        at = end;
        let rest = json[end..].trim_start();
        let text = serde_json::from_str::<String>(&json[start..end]).ok();
        let new = text.and_then(|text| changed.get(text.as_str()).copied());
        if let Some(new) = new.filter(|_| !rest.starts_with(':')) {
            out.push_str(&json[copied..start]);
            out.push_str(&serde_json::to_string(new).unwrap_or_default());
            copied = end;
        }
    }
    out.push_str(&json[copied..]);
    out
}

/// Collects each changed string as `old -> new`. False when another kind of
/// value changed, or one string got two masks.
fn changes<'a>(
    before: &'a Value,
    after: &'a Value,
    changed: &mut HashMap<&'a str, &'a str>,
) -> bool {
    match (before, after) {
        (Value::String(old), Value::String(new)) if old != new => {
            changed.insert(old, new).is_none_or(|other| other == new)
        }
        (Value::Object(old), Value::Object(new)) => old
            .iter()
            .all(|(key, value)| new.get(key).is_some_and(|n| changes(value, n, changed))),
        (Value::Array(old), Value::Array(new)) => {
            old.len() == new.len() && old.iter().zip(new).all(|(o, n)| changes(o, n, changed))
        }
        (old, new) => old == new,
    }
}

/// `text` with its ANSI escape sequences taken out: the `tracing` fmt output
/// puts color codes between a field name and its `=`.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let code = &rest[at + 2..];
        let end = code
            .find(|c: char| ('@'..='~').contains(&c))
            .map_or(code.len(), |i| i + 1);
        rest = &code[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests;
