//! The mask of what a replay prints. A replayed app gets the exact database replies, so its errors
//! and its calls can hold a secret that no name and no pattern gives away. The capture tells which
//! values are secrets.

use std::collections::BTreeSet;

use reproit_record::{Body, Call};
use serde_json::Value;

use super::compressed::UNREADABLE;
use super::encoded::encodings;
use super::parts::{call_headers, each_part};
use super::spread::{MIN_SPREAD, Spread, replace_short};
use super::{MASK, Redactor, is_redacted};
use crate::wire::bson::edit_bson;
use crate::wire::compressed::is_compressed;
use crate::wire::json::{Scalar, edit_scalars};

/// A shorter secret, such as `1` or `en`, is in most texts by chance.
const MIN_SHOWN: usize = 3;

/// Masks the known secrets of one capture, and what [`Redactor::text`] masks.
#[derive(Clone, Debug)]
pub struct Hider {
    redactor: Redactor,
    /// Masked wherever they occur, also encoded and in hex.
    long: Spread,
    /// Masked as whole words only.
    short: BTreeSet<String>,
    raw: Vec<Vec<u8>>,
    /// Masked in free text only. A replay compares values, which these must not change.
    printed: Spread,
    /// Some secrets are not known, so each text is masked whole.
    blind: bool,
}

impl Hider {
    #[must_use]
    pub fn new(redactor: &Redactor, secrets: &BTreeSet<String>) -> Self {
        // A mask can stand where a list of secrets was.
        let is_word = |secret: &str| matches!(secret, "true" | "false" | "null");
        let known = secrets.iter().filter(|secret| !is_redacted(secret) && !is_word(secret));
        let known: Vec<&String> = known.collect();
        let (mut long, mut short) = (BTreeSet::new(), BTreeSet::new());
        for secret in &known {
            // The app prints its output line by line, and a private key has many lines.
            let lines = secret.lines().map(str::trim).filter(|line| line.len() >= MIN_SPREAD);
            long.extend(lines.map(str::to_owned));
            if secret.len() >= MIN_SPREAD {
                long.extend(encodings(secret));
                long.insert(hex::encode(secret));
                long.insert((*secret).clone());
            } else if secret.len() >= MIN_SHOWN {
                short.insert((*secret).clone());
            }
        }
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let raw = known.iter().filter(|secret| secret.len() >= MIN_SHOWN);
        let raw = raw.flat_map(|secret| [secret.as_bytes().to_vec(), utf16(secret)]).collect();
        let long = Spread::new(long.iter());
        let printed = Spread::default();
        Self { redactor: redactor.clone(), long, short, raw, printed, blind: false }
    }

    /// Also masks `strings` in each free text, such as an error or a line of the app.
    #[must_use]
    pub fn printing_none_of(mut self, strings: &BTreeSet<String>) -> Self {
        self.printed = Spread::new(strings.iter());
        self
    }

    /// For a capture with a compressed body that cannot be read: any text can hold its secrets.
    #[must_use]
    pub fn blind(mut self, blind: bool) -> Self {
        self.blind = blind;
        self
    }

    /// Masks a text that a person or a log reads.
    pub fn text(&self, text: &mut String) {
        self.known(text);
        self.printed.apply(text, |_| MASK.to_owned());
        self.redactor.text(text);
    }

    /// Masks only the secrets of the capture.
    pub fn known(&self, text: &mut String) {
        if self.blind {
            if !text.is_empty() {
                UNREADABLE.clone_into(text);
            }
            return;
        }
        self.long.apply(text, |_| MASK.to_owned());
        let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        replace_short(
            &self.short,
            text,
            |_| MASK.to_owned(),
            |before, word, after| {
                let (first, last) = (word.chars().next(), word.chars().next_back());
                !(is_word(first) && is_word(before.chars().next_back())
                    || is_word(last) && is_word(after.chars().next()))
            },
        );
    }

    /// Masks the secrets of the capture in each text of `value`, and a number that is one.
    pub fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => self.known(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.value(item)),
            Value::Number(number) if self.blind || self.long.has(&number.to_string()) => {
                *value = MASK.into();
            }
            _ => {}
        }
    }

    /// Masks a call that is shown, not replayed, such as a divergence.
    pub fn call(&self, call: &mut Call) {
        // No rule reads compressed bytes, and base64 of them would print their secrets.
        if let Call::Http { headers, body, .. }
        | Call::Amqp { headers, body, .. }
        | Call::Nats { headers, payload: body, .. } = call
            && is_compressed(headers, body)
        {
            *body = Body::Text(format!("{MASK} (compressed body, {} bytes)", body.len()));
        }
        // First, because the pattern rules can cut a secret, and its rest would then stay.
        for (_, value) in call_headers(call).into_iter().flatten() {
            self.known(value);
        }
        if let Call::Http { url, .. } = call {
            self.known(url);
        }
        each_part(call, &mut |text| self.known(text), &mut |body| self.body(body));
        if let Call::Mongo { doc, .. } = call {
            self.document(doc);
        }
        self.redactor.mask_call(call);
    }

    fn body(&self, body: &mut Body) {
        match body {
            Body::Text(text) => {
                let edited = edit_scalars(text, |_, scalar| {
                    let (Scalar::Text(before) | Scalar::Number(before)) = scalar;
                    let mut text = before.to_owned();
                    self.known(&mut text);
                    (text != before).then_some(text)
                });
                match edited {
                    Some(edited) => *text = edited,
                    None => self.known(text),
                }
            }
            // The bytes have an unknown layout, so a body with a secret goes whole.
            Body::B64(_) => {
                let bytes = body.to_bytes().unwrap_or_default();
                let holds = |secret: &Vec<u8>| bytes.windows(secret.len()).any(|w| w == secret);
                if self.raw.iter().any(holds) {
                    *body = Body::Text(MASK.to_owned());
                }
            }
        }
    }

    /// BSON names its fields, so a document stays readable. One that does not parse goes whole.
    fn document(&self, doc: &mut Body) {
        let edited = edit_bson(&doc.to_bytes().unwrap_or_default(), &mut |name, scalar| {
            let is_text = matches!(scalar, Scalar::Text(_));
            let (Scalar::Text(before) | Scalar::Number(before)) = scalar;
            if self.redactor.blocks(name) && !before.is_empty() {
                let number = || serde_json::from_str(before).unwrap_or_default();
                let counts = !is_text && self.redactor.counts(name, &number());
                return (!counts).then(|| MASK.to_owned());
            }
            let mut text = before.to_owned();
            if is_text {
                self.text(&mut text);
            } else if self.long.has(before) {
                MASK.clone_into(&mut text);
            }
            (text != before).then_some(text)
        });
        *doc = edited.map_or_else(|| Body::Text(MASK.to_owned()), |doc| Body::from_bytes(&doc));
    }
}
