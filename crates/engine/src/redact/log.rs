//! The lines of the app's own loggers (decisions 257 and 294): pino and
//! winston lines, console output, and the `tracing` fmt output. A line keeps
//! its form. Its message words stay, with the secret and person names, field
//! rules, shapes, and known secrets masked. Each other field value (a JSON
//! field, or `name=value` in text) also gets default masking (decision 244).
//! A mask is the capture's mask of the same value.

use std::collections::HashMap;
use std::ops::Range;

use reproit_record::config::AppLogs;
use reproit_record::effect::{CardField, beside_person, card_field, is_person_key};
use reproit_record::limits::BODY_BYTES;
use serde_json::Value;

use super::defaults::stays_raw;
use super::scrub::{Secrets, replace_all};
use super::{
    Redactor, char_kinds, each_leaf, each_text, is_masked, is_prefixed_token, is_secret, pii,
    shape, url_password,
};

/// A longer line is replaced with a notice of its size: its scan would cost
/// unbounded work, and unscanned text must not leave.
const LINE_BYTES: usize = 4 * BODY_BYTES;
/// A text with more than `MATCHES_PER_TEXT` matches gets more rounds.
const PII_ROUNDS: usize = 16;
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
        let lock = self.journaled.read();
        let journaled = lock.unwrap_or_else(std::sync::PoisonError::into_inner);
        let (rule, known) = journaled.log_scan(line.as_bytes());
        drop(journaled);
        let words = !secret_words(line).is_empty();
        let hit = rule || !known.is_empty() || words || pii::has_any(line.as_bytes());
        // With no hit only default masking of the fields can change a line.
        if !hit && !line.starts_with('{') && memchr::memchr(b'=', line.as_bytes()).is_none() {
            return None;
        }
        let (body, end) = line.split_at(line.trim_end_matches(['\r', '\n']).len());
        let plain = body.contains('\x1b').then(|| strip_ansi(body));
        let body = plain.as_deref().unwrap_or(body);
        // A line that is not a JSON object is one string, and stays one.
        let parsed = serde_json::from_str::<Value>(body).ok();
        let text = || Value::String(body.to_owned());
        let before = parsed.filter(Value::is_object).unwrap_or_else(text);
        let mut after = before.clone();
        if hit {
            self.mask_log_value(&mut after, known);
        }
        match &mut after {
            Value::String(text) => self.default_pairs(text),
            object => self.default_log("", object),
        }
        if after == before {
            return None;
        }
        let text = after.as_str();
        let masked = text.map_or_else(|| write_back(body, &before, &after), str::to_owned);
        (masked != body).then(|| format!("{masked}{end}"))
    }

    fn mask_log_value(&self, value: &mut Value, known: Vec<(String, String)>) {
        let mut secrets = Secrets::default();
        self.mask_document(value, &mut secrets);
        each_text(value, &mut |text| self.mask_log_text(text, &mut secrets));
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
            Value::Array(items) => items.iter_mut().for_each(|i| self.mask_card_numbers(i)),
            _ => {}
        }
    }

    /// Default masking of the value of each `name=value` field of a text
    /// line. A pair inside a value (a query in a URL) goes with that value.
    fn default_pairs(&self, text: &mut String) {
        let (mut pairs, mut after) = (Vec::new(), 0);
        for (name, value) in log_pairs(text) {
            let equals = text.as_bytes().get(name.end) == Some(&b'=');
            if name.start >= after && equals && !stays_raw(&text[value.clone()]) {
                after = value.end;
                pairs.push((name, value));
            }
        }
        for (name, value) in pairs.into_iter().rev() {
            let mut found = Value::String(text[value.clone()].to_owned());
            self.default_log(&text[name], &mut found);
            text.replace_range(value, found.as_str().unwrap_or_default());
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
        let before = bytes[..name_end].iter().rev();
        let start = name_end - before.take_while(|b| name_byte(**b)).count();
        let colon = bytes[at] == b':';
        let spaces = bytes[at + 1..].iter().take_while(|&&b| colon && b == b' ');
        let from = at + 1 + spaces.count();
        let value = if bytes.get(from) == Some(&b'"') {
            shape::string_end(bytes, from).map(|end| from + 1..end - 1)
        } else {
            let stop = |b: &u8| b.is_ascii_whitespace() || b",;&)}]\"".contains(b);
            let len = bytes[from..].iter().position(stop);
            Some(from..len.map_or(bytes.len(), |len| from + len))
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
    let (mut found, mut scheme) = (Vec::new(), false);
    // Bytes, not chars: each token byte is ASCII, so a byte of a longer
    // UTF-8 char ends a word as the char would. A log line goes through here
    // whole, so the scan is on the hot path of each line.
    let token_byte = |b: &u8| b.is_ascii_alphanumeric() || b"_-.+/".contains(b);
    let mut start = 0;
    while start < text.len() {
        let rest = &text.as_bytes()[start..];
        let len = rest.iter().take_while(|b| token_byte(b)).count();
        if len == 0 {
            start += 1;
            continue;
        }
        // It starts and ends next to an ASCII byte: on char boundaries.
        let word = &text[start..start + len];
        start += len + 1;
        // A token, not a word of prose (`basic settings`).
        let token = scheme && len >= SCHEME_TOKEN_CHARS && char_kinds(word) >= 2;
        if token || is_prefixed_token(word) {
            found.push(at(word)..at(word) + len);
        }
        scheme = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
    }
    if memchr::memmem::find(text.as_bytes(), b"://").is_none() {
        return found;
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
        let end = code.find(|c: char| ('@'..='~').contains(&c));
        rest = &code[end.map_or(code.len(), |i| i + 1)..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests;
