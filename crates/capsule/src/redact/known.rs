//! The secrets of one capture with their placeholders, and the texts and calls that lose them.
//!
//! In replay, the app gets the placeholder of a secret from the redacted request, and the exact
//! secret from a database reply. Its calls can hold both, where the recorded call holds one of them.
//! [`Known::of`] gives both calls the same form: each secret becomes its placeholder.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use reproit_record::{Body, Call, Capture, MAX_KEPT_SECRET_BYTES, MssqlParam, Reply};
use serde_json::Value;

use super::bson::edit_bson;
use super::encoded::encodings;
use super::json::{Scalar, edit_values, requote};
use super::pairs::{BodyKind, body_kind};
use super::parts::each_part;
use super::placeholder::has_placeholder;
use super::spread::Spread;

/// Replaces each known secret with its placeholder.
#[derive(Clone, Debug, Default)]
pub struct Known {
    spread: Spread,
    /// The placeholder of each secret, and of each encoded form of it.
    tokens: HashMap<String, String>,
    /// A secret can be a list or an object, which the app gets as one placeholder.
    containers: bool,
}

impl Known {
    /// The secrets that `capture` still holds, for a comparison that treats both sides alike. Short
    /// ones count too, so a text of the app that only looks like one changes on both sides.
    #[must_use]
    pub fn of(capture: &Capture) -> Self {
        Self::every(Self::forms(capture))
    }

    /// Like [`Self::of`], with only the secrets that are long enough to replace wherever they
    /// occur. For a writer that keeps other text, such as an export.
    #[must_use]
    pub fn long_of(capture: &Capture) -> Self {
        Self::new(Self::forms(capture))
    }

    fn forms(capture: &Capture) -> HashMap<String, String> {
        let mut tokens: HashMap<String, String> =
            capture.kept_secrets.iter().map(|(s, t)| (s.clone(), t.clone())).collect();
        for (secret, token) in tokens.clone() {
            for form in encodings(&secret) {
                tokens.entry(form).or_insert_with(|| token.clone());
            }
        }
        tokens
    }

    /// Like [`Self::new`], and the short ones are replaced too.
    pub(super) fn every(tokens: HashMap<String, String>) -> Self {
        Self { spread: Spread::every(tokens.keys()), ..Self::new(tokens) }
    }

    /// The secrets that are long enough to replace wherever they occur.
    pub(super) fn new(tokens: HashMap<String, String>) -> Self {
        let spread = Spread::new(tokens.keys());
        let containers = tokens.keys().any(|secret| secret.starts_with(['{', '[']));
        Self { spread, tokens, containers }
    }

    fn token(&self, secret: &str) -> String {
        self.tokens.get(secret).cloned().unwrap_or_else(|| secret.to_owned())
    }

    /// Replaces the secrets in `text`. The app can send on a string of a body as it is, so a string
    /// has the same result inside the body and alone.
    pub fn text(&self, text: &mut String) {
        if self.spread.is_empty() {
            return;
        }
        // A secret can be a JSON text itself, which goes whole.
        if self.spread.has(text) {
            *text = self.token(text);
            return;
        }
        let edited = edit_values(text, |_, raw| {
            if raw.is_container() {
                return self.container(raw.text()).map(|token| requote("", &token));
            }
            let value = match raw.first() {
                b'"' => serde_json::from_str(raw.text()).ok()?,
                b'-' | b'0'..=b'9' => raw.text().to_owned(),
                _ => return None,
            };
            let mut edited = value.clone();
            self.text(&mut edited);
            (edited != value).then(|| requote(raw.text(), &edited))
        });
        if let Some(edited) = edited {
            *text = edited;
            return;
        }
        self.spread.apply(text, |secret| self.token(secret));
    }

    /// The placeholder of a list or an object that is a secret as a whole.
    fn container(&self, raw: &str) -> Option<String> {
        if !self.containers {
            return None;
        }
        let compact = serde_json::from_str::<Value>(raw).ok()?.to_string();
        self.spread.has(&compact).then(|| self.token(&compact))
    }

    pub(super) fn value(&self, value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.value(item)),
            Value::String(text) => self.text(text),
            Value::Number(number) => {
                let before = number.to_string();
                let mut text = before.clone();
                self.text(&mut text);
                if text != before {
                    *value = text.into();
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }

    pub fn body(&self, body: &mut Body) {
        if let Body::Text(text) = body {
            self.text(text);
        }
    }

    /// Replaces the secrets of the fields that identify a call. gRPC and protobuf bodies stay.
    pub fn call(&self, call: &mut Call) {
        match call {
            Call::Http { url, headers, .. } => {
                self.text(url);
                if body_kind(headers) == BodyKind::Opaque {
                    return;
                }
            }
            Call::Mongo { doc, .. } if !self.spread.is_empty() => {
                let bytes = doc.to_bytes().ok();
                if let Some(edited) = bytes.and_then(|bytes| self.bson(&bytes)) {
                    *doc = Body::from_bytes(&edited);
                }
            }
            _ => {}
        }
        each_part(call, &mut |text| self.text(text), &mut |body| self.body(body));
    }

    fn bson(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        edit_bson(bytes, &mut |_, scalar| match scalar {
            Scalar::Text(before) => {
                let mut text = before.to_owned();
                self.text(&mut text);
                (text != before).then_some(text)
            }
            Scalar::Number(number) => self.spread.has(number).then(|| self.token(number)),
        })
    }

    /// `call` in the form that replay compares.
    #[must_use]
    pub fn comparable(&self, call: &Call) -> Call {
        let mut call = call.clone();
        self.call(&mut call);
        if let Call::Mssql { declared, params, .. } = &mut call
            && params.iter().any(is_wide_placeholder)
        {
            *declared = without_lengths(declared);
            params.iter_mut().filter(|p| is_wide_placeholder(p)).for_each(clear_length);
        }
        call
    }

    /// The placeholders of the secrets that an exact part of the redacted `capture` holds. `plain`
    /// gives the value that the app has for an encoded form.
    pub(super) fn kept<'a>(
        &self,
        capture: &mut Capture,
        plain: impl Fn(&'a str) -> &'a str,
        forms: impl Iterator<Item = &'a String>,
    ) -> BTreeMap<String, String> {
        if self.spread.is_empty() {
            return BTreeMap::new();
        }
        let mut hits = BTreeSet::new();
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            if let Call::Http { url, .. } = &effect.call {
                self.spread.hits(url, &mut hits);
            }
            if let Call::Http { body, .. } | Call::Mongo { doc: body, .. } = &effect.call {
                self.find(body, &mut hits);
            }
            let mut texts = BTreeSet::new();
            each_part(&mut effect.call, &mut |t| self.spread.hits(t, &mut texts), &mut |body| {
                self.find(body, &mut hits);
            });
            hits.append(&mut texts);
            self.find(reply_bytes(&effect.reply), &mut hits);
        }
        self.find(&capture.request.body, &mut hits);
        for claim in &capture.ticks.auth {
            self.spread.hits(&claim.to_string(), &mut hits);
        }
        let mut kept = BTreeMap::new();
        let mut size = 0;
        for form in forms.filter(|form| hits.contains(*form)) {
            let plain = plain(form);
            // The app can have read an encoded form that no encoder of `encodings` writes.
            let odd = (plain != form && !encodings(plain).contains(form)).then_some(form.as_str());
            for secret in odd.into_iter().chain([plain]) {
                let token = self.token(form);
                size += token.len() + secret.len();
                if size > MAX_KEPT_SECRET_BYTES {
                    return kept;
                }
                kept.insert(secret.to_owned(), token);
            }
        }
        kept
    }

    fn find(&self, body: &Body, hits: &mut BTreeSet<String>) {
        let Ok(bytes) = body.to_bytes() else { return };
        self.spread.hits(&String::from_utf8_lossy(&bytes), hits);
        // SQL Server sends text as UTF-16, at an even or an odd place.
        if bytes.contains(&0) {
            for bytes in [&bytes[..], &bytes[1..]] {
                let units = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair));
                let units: Vec<u16> = units.collect();
                self.spread.hits(&String::from_utf16_lossy(&units), hits);
            }
        }
    }
}

fn reply_bytes(reply: &Reply) -> &Body {
    match reply {
        Reply::Http { body, .. } => body,
        Reply::Postgres { wire }
        | Reply::Redis { wire }
        | Reply::Mysql { wire }
        | Reply::Mongo { wire }
        | Reply::Nats { wire }
        | Reply::Amqp { wire }
        | Reply::Kafka { wire, .. }
        | Reply::Mssql { wire } => wire,
    }
}

/// `nvarchar` and `nchar`, whose values a capture holds as text.
const WIDE_TYPES: [u8; 2] = [0xE7, 0xEF];

/// True for a text parameter with a placeholder. A driver declares such a parameter with the length
/// of its value, and a placeholder has another length than the secret.
fn is_wide_placeholder(param: &MssqlParam) -> bool {
    let info = param.type_info.to_bytes().unwrap_or_default();
    info.get(1).is_some_and(|kind| WIDE_TYPES.contains(kind))
        && param.value.as_ref().and_then(Body::as_text).is_some_and(has_placeholder)
}

/// Sets the largest length of the type to zero: two bytes after the flags and the type.
fn clear_length(param: &mut MssqlParam) {
    let mut info = param.type_info.to_bytes().unwrap_or_default();
    if let Some(length) = info.get_mut(2..4) {
        length.fill(0);
        param.type_info = Body::from_bytes(&info);
    }
}

/// `@p nvarchar(20)` without the lengths of its text types.
fn without_lengths(declared: &str) -> String {
    let mut parts = declared.split("char(");
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |out, part| {
        out + "char(" + part.trim_start_matches(|c: char| c.is_ascii_digit())
    })
}
