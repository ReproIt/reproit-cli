//! One placeholder for one secret in all captures of a trace. Each capture has its own random key,
//! so a caller and its callee give the same secret two placeholders. In a trace replay the callee
//! gets the one of the caller, and its recorded calls must hold that one.
//!
//! The two captures hold the same request, as the caller sent it and as the callee got it. Their
//! placeholders are at the same places, which gives the pairs. A key from the trace ID would need
//! no pairs, but Cloud and the logs can read that ID, and a short password could then be guessed
//! from its placeholder.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reproit_record::{Body, Call, Capture, HttpRequest, Reply};
use serde_json::Value;

use super::placeholder::PLACEHOLDERS;

/// Gives the secrets that `caller` sent to `callee`, and got from it, the placeholders of `caller`.
/// Call it for the captures of a trace from the first caller on. The call keys stay as they are.
pub fn link(caller: &mut Capture, hop: &mut Capture) {
    let mut pairs = Pairs::default();
    for effect in &caller.effects {
        let Call::Http { method, url, headers, body } = &effect.call else { continue };
        let sent = Message { headers, body };
        let got = Message { headers: &hop.request.headers, body: &hop.request.body };
        if !is_same_request((method, url), &hop.request) {
            continue;
        }
        pairs.text(path_of(url), &hop.request.target);
        pairs.message(&sent, &got);
        if let (Reply::Http { headers, body, .. }, Some(response)) =
            (&effect.reply, &hop.outcome.response)
        {
            let answer = Message { headers: &response.headers, body: &response.body };
            pairs.message(&Message { headers, body }, &answer);
        }
    }
    pairs.apply(caller, hop);
}

struct Message<'a> {
    headers: &'a [(String, String)],
    body: &'a Body,
}

/// The path and the query of an absolute URL.
fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find(['/', '?']).map_or("/", |at| &rest[at..])
}

fn is_same_request((method, url): (&str, &str), request: &HttpRequest) -> bool {
    let route = |target: &str| target.split('?').next().unwrap_or_default().to_owned();
    let (sent, got) = (route(path_of(url)), route(&request.target));
    method.eq_ignore_ascii_case(&request.method)
        && (sent == got || holes(&sent, &got).is_some() || holes(&got, &sent).is_some())
}

/// What each side holds at the places of the placeholders.
#[derive(Default)]
struct Pairs {
    /// The placeholder of the callee, and that of the caller for the same secret.
    names: BTreeMap<String, String>,
    /// Placeholders with the secret that the other side did not redact.
    secrets: BTreeMap<String, String>,
}

impl Pairs {
    fn message(&mut self, caller: &Message, hop: &Message) {
        for (name, value) in caller.headers {
            let mut same = hop.headers.iter().filter(|(other, _)| other.eq_ignore_ascii_case(name));
            // A repeated header has no certain partner.
            if let (Some((_, other)), None) = (same.next(), same.next()) {
                self.text(value, other);
            }
        }
        let (Some(sent), Some(got)) = (caller.body.as_text(), hop.body.as_text()) else {
            return;
        };
        match (serde_json::from_str(sent), serde_json::from_str(got)) {
            (Ok(sent), Ok(got)) => self.value(&sent, &got),
            _ => self.text(sent, got),
        }
    }

    fn value(&mut self, caller: &Value, hop: &Value) {
        match (caller, hop) {
            (Value::Object(caller), Value::Object(hop)) => {
                for (name, value) in caller {
                    if let Some(other) = hop.get(name) {
                        self.value(value, other);
                    }
                }
            }
            (Value::Array(caller), Value::Array(hop)) if caller.len() == hop.len() => {
                caller.iter().zip(hop).for_each(|(one, other)| self.value(one, other));
            }
            (Value::Null | Value::Bool(_), _) | (_, Value::Null | Value::Bool(_)) => {}
            // One side can hold a number, a list, or an object that the other side redacted.
            _ => {
                let plain = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                self.text(&plain(caller), &plain(hop));
            }
        }
    }

    fn text(&mut self, caller: &str, hop: &str) {
        let mut add = |sent: &str, got: &str| match (is_token(sent), is_token(got)) {
            (true, true) if sent != got => {
                self.names.entry(got.to_owned()).or_insert_with(|| sent.to_owned());
            }
            (true, false) => {
                self.secrets.entry(sent.to_owned()).or_insert_with(|| got.to_owned());
            }
            (false, true) => {
                self.secrets.entry(got.to_owned()).or_insert_with(|| sent.to_owned());
            }
            _ => {}
        };
        if let Some(values) = holes(hop, caller) {
            for (got, sent) in values {
                add(sent, got);
            }
        } else if let Some(values) = holes(caller, hop) {
            for (sent, got) in values {
                add(sent, got);
            }
        }
    }

    fn apply(mut self, caller: &mut Capture, hop: &mut Capture) {
        // Both can hold a secret exactly, and one can hold it where the other has a placeholder.
        let seen = self.secrets.iter().map(|(token, secret)| (secret, token));
        for (secret, token) in hop.kept_secrets.iter().chain(seen) {
            if let Some(name) = caller.kept_secrets.get(secret).filter(|name| *name != token) {
                self.names.entry(token.clone()).or_insert_with(|| name.clone());
            }
        }
        rename(hop, &self.names);
        for (token, secret) in self.secrets {
            let name = self.names.get(&token).cloned().unwrap_or(token);
            hop.kept_secrets.entry(secret).or_insert(name);
        }
        // Each service can send on what the other one got from its database.
        for (secret, token) in &caller.kept_secrets {
            hop.kept_secrets.insert(secret.clone(), token.clone());
        }
        caller.kept_secrets.clone_from(&hop.kept_secrets);
    }
}

fn is_token(text: &str) -> bool {
    PLACEHOLDERS.find(text).is_some_and(|found| found.range() == (0..text.len()))
}

/// The placeholders of `pattern` with what `text` holds at their places. `None` when it has no
/// placeholder, or when the rest of the two texts differs.
fn holes<'a>(pattern: &'a str, text: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let found: Vec<_> = PLACEHOLDERS.find_iter(pattern).collect();
    let mut rest = text.strip_prefix(&pattern[..found.first()?.start()])?;
    let mut out = Vec::new();
    for (at, hole) in found.iter().enumerate() {
        let next = found.get(at + 1);
        let after = &pattern[hole.end()..next.map_or(pattern.len(), regex::Match::start)];
        let len = match next {
            None => rest.strip_suffix(after)?.len(),
            // Two placeholders side by side have no border between their values.
            Some(_) if after.is_empty() => return None,
            Some(_) => rest.find(after)?,
        };
        out.push((hole.as_str(), &rest[..len]));
        rest = &rest[len + after.len()..];
    }
    Some(out)
}

/// Replaces placeholders in every text and in the bytes of `capture`. Both forms have the same
/// length, so the lengths inside binary data stay right.
fn rename(capture: &mut Capture, names: &BTreeMap<String, String>) {
    if names.is_empty() {
        return;
    }
    // A capture is always valid JSON of its own type, and only placeholders change in it.
    let Ok(mut json) = serde_json::to_value(&*capture) else { return };
    rename_value(&mut json, names);
    if let Ok(renamed) = serde_json::from_value(json) {
        *capture = renamed;
    }
}

fn rename_value(value: &mut Value, names: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(renamed) = renamed(text, names) {
                *text = renamed;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| rename_value(item, names)),
        Value::Object(map) => {
            if map.len() == 1
                && let Some(Value::String(b64)) = map.get_mut("b64")
                && let Ok(bytes) = STANDARD.decode(b64.as_bytes())
            {
                *b64 = STANDARD.encode(renamed_bytes(bytes, names));
                return;
            }
            let entries = std::mem::take(map).into_iter().map(|(name, mut value)| {
                rename_value(&mut value, names);
                (renamed(&name, names).unwrap_or(name), value)
            });
            *map = entries.collect();
        }
        _ => {}
    }
}

fn renamed(text: &str, names: &BTreeMap<String, String>) -> Option<String> {
    let swap = |found: &regex::Captures| names.get(&found[0]).map_or(&found[0], |n| n).to_owned();
    let out = PLACEHOLDERS.replace_all(text, swap);
    (out != text).then(|| out.into_owned())
}

fn renamed_bytes(mut bytes: Vec<u8>, names: &BTreeMap<String, String>) -> Vec<u8> {
    for at in 0..bytes.len() {
        let token = bytes[at..].first_chunk::<20>().filter(|token| token.starts_with(b"tok_"));
        let name = token.and_then(|token| names.get(std::str::from_utf8(token).ok()?));
        if let Some(name) = name {
            bytes[at..at + name.len()].copy_from_slice(name.as_bytes());
        }
    }
    bytes
}
