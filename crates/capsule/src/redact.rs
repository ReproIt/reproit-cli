//! Record-time redaction of secrets, before a capture is sealed. Each distinct secret becomes a
//! placeholder `tok_<16 hex>`: an HMAC of the secret under a random key that exists only while
//! one capture is redacted, so no live token is stored and no placeholder can be reversed.
//!
//! Secrets come from what replay gives the app: the inbound request, HTTP replies, and recorded
//! values (blocked headers, blocked JSON fields, and secret patterns). Each such secret gets the
//! same placeholder everywhere in the capture, also inside the keyed fields of outbound HTTP,
//! Postgres, MySQL, and Redis calls, and the call keys are computed again. A session or API-key
//! lookup that the app makes with the token it got then replays with the placeholder it gets.
//! Secrets that the app reads from its own config stay exact in keyed fields, because replay
//! sends them again.
//! Blocked headers of outbound HTTP calls and broker publishes (NATS, AMQP, Kafka) are never in
//! a key and always get a placeholder. Publish payloads are treated as HTTP call bodies.
//! Database, cache, MongoDB, and broker reply wire bytes and `b64` bodies stay exact: encryption
//! covers them. Broker handshakes (NATS `CONNECT`, AMQP `Connection.StartOk`, Kafka SASL) are
//! never recorded, so their credentials never reach a capture.
//!
//! A placeholder cannot pass real verification. An app that checks a JWT or token in process
//! wraps the check in the shim's verify-auth hook, which records only the claims. Without it the
//! app may answer 401 in replay, and replay then refuses a `fixed` verdict (see
//! `masked_inbound`). `[redact] inbound = false` keeps the inbound request exact.
//! gRPC and protobuf bodies are never searched or rewritten, only their headers.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Body, Call, Capture, Effect, HttpRequest, JOB_METHOD, Reply};
use serde_json::Value;

mod cookie;
mod encoded;
mod fields;
mod job;
mod pairs;
mod parts;
mod placeholder;
mod portable;
mod shown;
mod spread;
mod text;

use cookie::blocked_header;
use encoded::encodings;
use fields::{blocked_fields, counts_tokens, describes_token, is_blocked_field};
use pairs::{BodyKind, body_kind, mask_pairs, percent_decode};
use parts::{Scalar, call_headers, each_part, edit_json, strings_mut};
use placeholder::placeholder;
pub(crate) use placeholder::stable_hash;
pub use placeholder::{is_redacted, masked_inbound};
pub use portable::placeholder_ranges;
use spread::{MIN_SPREAD, Spread, mask_short};
use text::{Patterns, is_secret_name};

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

/// Removes secrets from a capture.
#[derive(Clone, Debug)]
pub struct Redactor {
    headers: Vec<String>,
    fields: Vec<String>,
    patterns: Patterns,
    inbound: bool,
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
        Self {
            headers: headers.collect(),
            fields: fields.filter(|f| !f.is_empty()).collect(),
            patterns: Patterns::new(),
            inbound: true,
        }
    }

    /// Leaves the inbound request exact (`[redact] inbound = false`). Encryption still covers it.
    #[must_use]
    pub fn keep_inbound(mut self) -> Self {
        self.inbound = false;
        self
    }

    /// Replaces the secrets of `capture` with placeholders under a new random key.
    ///
    /// # Panics
    /// When the OS random source fails.
    pub fn redact(&self, capture: &mut Capture) {
        let key = crate::try_random().expect("the OS random source failed");
        self.redact_with_key(capture, key);
    }

    /// Like [`Self::redact`] under a key the caller drew, for a caller that must not panic.
    pub fn redact_with_key(&self, capture: &mut Capture, key: [u8; 32]) {
        self.run(capture, key, BTreeSet::new());
    }

    /// Returns the secrets that it found.
    fn run(
        &self,
        capture: &mut Capture,
        key: [u8; 32],
        issued: BTreeSet<String>,
    ) -> BTreeSet<String> {
        // A job goes through the rules of a request.
        capture.merge_job();
        let mut pass = Pass {
            redactor: self,
            key,
            collecting: true,
            found: BTreeSet::new(),
            issued,
            alias: BTreeMap::new(),
            inner: BTreeSet::new(),
            spread: Spread::default(),
        };
        // First only find the secrets. All texts then lose them in the same order, so a text that
        // the app got and sent on is the same in both places, also when two secrets overlap.
        // A kept inbound request is searched too, so that its secrets leave the outcome.
        let mut copy = capture.clone();
        pass.request(&mut copy.request);
        // Secrets of a kept request stay exact in effects, since replay sends them again.
        let kept = (!self.inbound).then(|| (inbound_text(&capture.request), pass.found.clone()));
        pass.received(&mut copy);
        pass.collecting = false;
        let kept_out = |s: &str| kept.as_ref().is_some_and(|(t, f)| t.contains(s) || f.contains(s));
        // An app gets a short secret decoded, where it stays, so its longer encoded form stays too.
        let short = |s: &str| pass.alias.get(s).is_some_and(|s| s.len() < MIN_SPREAD);
        let found = pass.found.iter().filter(|s| s.len() >= MIN_SPREAD && !short(s));
        let found = found.filter(|s| !kept_out(s)).cloned().collect();
        pass.spread_all(found);
        if self.inbound {
            let req = &mut capture.request;
            pass.spread_http(&mut req.headers, &mut req.body);
            pass.spread(&mut req.target);
            pass.request(req);
        }
        if let Some(response) = &mut capture.outcome.response {
            pass.spread_http(&mut response.headers, &mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        effects.chain(&mut capture.support).for_each(|effect| pass.effect(effect));
        let values = capture.ticks.values.values_mut().flatten().chain(&mut capture.ticks.auth);
        values.for_each(|value| pass.spread_value(value));
        pass.received(capture);
        // The error text and the assert reason reach Cloud and notices in clear.
        pass.found.append(&mut pass.inner);
        pass.spread_all(pass.found.clone());
        let (error, reason) = (capture.outcome.error.as_mut(), &mut capture.outcome.capture_reason);
        let error = error.into_iter().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
        for text in error.flatten().chain(reason.as_mut()) {
            pass.spread(text);
            pass.free(text);
        }
        // A frame is a place in the code and part of the fingerprint, so a short match is chance.
        let message = capture.outcome.error.as_mut().map(|e| &mut e.message);
        let texts = message.into_iter().chain(&mut capture.outcome.capture_reason);
        let found = pass.with_encodings(pass.found.clone());
        texts.for_each(|text| {
            // First, because a short secret can match a part of the hex by chance.
            self.patterns.mask_hex(&self.fields, text);
            mask_short(&found, text);
        });
        capture.split_job();
        pass.found
    }

    /// Masks the secrets of a free text that is only read, for example in a failure notice.
    pub fn text(&self, text: &mut String) {
        self.patterns.replace(&self.fields, text, |_| MASK.to_owned());
        self.patterns.mask_read_only(&self.fields, text);
    }
}

fn inbound_text(req: &HttpRequest) -> String {
    let headers = req.headers.iter().map(|(_, v)| v.as_str());
    let body = req.body.as_text().unwrap_or_default();
    headers.chain([req.target.as_str(), body]).collect::<Vec<_>>().join("\n")
}

/// One redaction of one capture: the key, the secrets found so far, and those to spread.
struct Pass<'a> {
    redactor: &'a Redactor,
    key: [u8; 32],
    /// The first pass finds the secrets and leaves each text as it is.
    collecting: bool,
    found: BTreeSet<String>,
    /// The placeholders given out, which a later rule must not take for a secret.
    issued: BTreeSet<String>,
    /// An encoded secret and its decoded form, which share one placeholder.
    alias: BTreeMap<String, String>,
    /// Secrets inside a text that holds JSON, which stay there. The app can use that text as it is,
    /// so a rewrite would break replay. Only the texts that leave the sealed bytes lose them.
    inner: BTreeSet<String>,
    spread: Spread,
}

impl Pass<'_> {
    fn request(&mut self, req: &mut HttpRequest) {
        if req.method == JOB_METHOD {
            self.metadata(&mut req.headers);
        }
        self.http(&mut req.headers, &mut req.body);
        self.query(&mut req.target);
        self.free(&mut req.target);
    }

    /// The response, and what replay gives the app besides the request: HTTP replies, recorded
    /// values, and auth claims.
    fn received(&mut self, capture: &mut Capture) {
        if let Some(response) = &mut capture.outcome.response {
            self.http(&mut response.headers, &mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            if let Reply::Http { headers, body, trailers, .. } = &mut effect.reply {
                self.http(headers, body);
                self.headers(trailers);
            }
        }
        let values = capture.ticks.values.values_mut().flatten();
        values.chain(&mut capture.ticks.auth).for_each(|value| self.value(value));
    }

    fn token(&mut self, secret: &str) -> String {
        if self.issued.contains(secret) {
            return secret.to_owned();
        }
        self.found.insert(secret.to_owned());
        if self.collecting {
            return secret.to_owned();
        }
        let token = placeholder(&self.key, secret);
        self.issued.insert(token.clone());
        token
    }

    /// The placeholder of a query or form value. The app decodes it, so the decoded value is the
    /// secret that later calls hold.
    fn pair_token(&mut self, raw: &str) -> String {
        self.encoded_token(raw, percent_decode(raw))
    }

    fn encoded_token(&mut self, raw: &str, secret: String) -> String {
        if secret == raw || self.issued.contains(raw) {
            return self.token(raw);
        }
        // The rule that found it first knows best what a `+` means.
        if self.collecting && self.alias.contains_key(raw) {
            return raw.to_owned();
        }
        let token = self.token(&secret);
        self.found.insert(raw.to_owned());
        self.alias.insert(raw.to_owned(), secret);
        if self.collecting { raw.to_owned() } else { token }
    }

    fn pairs(&mut self, text: &str) -> String {
        let fields = &self.redactor.fields;
        mask_pairs(fields, text, |raw| self.pair_token(raw))
    }

    fn query(&mut self, target: &mut String) {
        if let Some((path, query)) = target.split_once('?') {
            *target = format!("{path}?{}", self.pairs(query));
        }
    }

    fn headers(&mut self, headers: &mut [(String, String)]) {
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if self.redactor.headers.contains(&name) {
                *value = blocked_header(&name, value, &mut |secret| self.token(secret));
            } else {
                self.free(value);
            }
        }
    }

    fn body(&mut self, body: &mut Body, form: bool) {
        let Body::Text(text) = body else { return };
        match serde_json::from_str::<Value>(text) {
            Ok(mut json) => {
                if self.json(&mut json)
                    && let Ok(redacted) = serde_json::to_string(&json)
                {
                    *text = redacted;
                }
            }
            // A JSON body under a form content type, as `curl -d` sends it, is JSON above.
            Err(_) if form => *text = self.pairs(text),
            Err(_) => {}
        }
        self.free(text);
    }

    fn json(&mut self, value: &mut Value) -> bool {
        let redactor = self.redactor;
        blocked_fields(&redactor.fields, value, &mut |secret| self.token(secret))
    }

    fn value(&mut self, value: &mut Value) {
        self.json(value);
        strings_mut(value, &mut |text| self.free(text));
    }

    fn free(&mut self, text: &mut String) {
        let redactor = self.redactor;
        let edited = edit_json(text, |name, scalar| {
            let Scalar::Text(before) = scalar else { return None };
            let mut value = before.to_owned();
            if !value.is_empty() && name.is_some_and(|name| is_secret_name(&redactor.fields, name))
            {
                return Some(self.token(&value));
            }
            self.free(&mut value);
            (value != before).then_some(value)
        });
        if let Some(edited) = edited {
            // What the edit leaves: numbers and lists under a blocked name.
            if let Ok(mut inner) = serde_json::from_str::<Value>(&edited) {
                blocked_fields(&redactor.fields, &mut inner, &mut |secret| {
                    if !self.issued.contains(secret) {
                        self.inner.insert(secret.to_owned());
                    }
                    MASK.to_owned()
                });
            }
            *text = edited;
            return;
        }
        redactor.patterns.replace(&redactor.fields, text, |raw| {
            // In a URL, a `+` of a token stays or is encoded. It is never a space.
            self.encoded_token(raw, percent_decode(&raw.replace('+', "%2B")))
        });
    }

    /// `secrets` with the forms that an app or a driver writes in a URL or in JSON.
    fn with_encodings(&mut self, mut secrets: BTreeSet<String>) -> BTreeSet<String> {
        for secret in secrets.clone() {
            // The forms of an encoded secret come from its decoded form.
            let known = self.alias.contains_key(&secret);
            for form in encodings(&secret).into_iter().filter(|_| !known) {
                if secrets.insert(form.clone()) {
                    self.alias.insert(form, secret.clone());
                }
            }
        }
        secrets
    }

    fn spread_all(&mut self, secrets: BTreeSet<String>) {
        let issued: Vec<String> = secrets.iter().map(|s| self.placeholder(s)).collect();
        self.issued.extend(issued);
        self.spread = Spread::new(self.with_encodings(secrets).iter());
    }

    /// The placeholder of a secret, or of the decoded form of an encoded one.
    fn placeholder(&self, secret: &str) -> String {
        placeholder(&self.key, self.alias.get(secret).map_or(secret, String::as_str))
    }

    /// Replaces the found secrets in `text`. The app can send on a string of a body as it is, so a
    /// string has the same result inside the body and alone.
    fn spread(&self, text: &mut String) {
        // A secret can be a JSON text itself, which goes whole.
        if self.spread.has(text) {
            *text = self.placeholder(text);
            return;
        }
        let edited = edit_json(text, |_, scalar| {
            let (Scalar::Text(value) | Scalar::Number(value)) = scalar;
            let mut edited = value.to_owned();
            self.spread(&mut edited);
            (edited != value).then_some(edited)
        });
        if let Some(edited) = edited {
            *text = edited;
            return;
        }
        self.spread.apply(text, |secret| self.placeholder(secret));
    }

    fn spread_value(&self, value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| self.spread_value(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.spread_value(item)),
            Value::String(text) => self.spread(text),
            Value::Number(number) => {
                let mut text = number.to_string();
                self.spread(&mut text);
                if text != number.to_string() {
                    *value = text.into();
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }

    fn spread_http(&self, headers: &mut [(String, String)], body: &mut Body) {
        let kind = body_kind(headers);
        for (_, value) in headers {
            self.spread(value);
        }
        if kind != BodyKind::Opaque {
            self.spread_body(body);
        }
    }

    fn spread_body(&self, body: &mut Body) {
        if let Body::Text(text) = body {
            self.spread(text);
        }
    }

    fn http(&mut self, headers: &mut [(String, String)], body: &mut Body) {
        let kind = body_kind(headers);
        self.headers(headers);
        if kind != BodyKind::Opaque {
            self.body(body, kind == BodyKind::Form);
        }
    }

    /// Spreads into every text field of the effect, places blocked outbound HTTP headers, and
    /// computes the key again, since a keyed field may now hold a placeholder.
    fn effect(&mut self, effect: &mut Effect) {
        for headers in call_headers(&mut effect.call) {
            self.headers(headers);
            for (_, value) in headers.iter_mut() {
                self.spread(value);
            }
        }
        if let Call::Http { url, .. } = &mut effect.call {
            self.spread(url);
        }
        // Mongo wire bytes and gRPC bodies stay exact: encryption covers them.
        let exact = match &effect.call {
            Call::Mongo { .. } => true,
            Call::Http { headers, .. } => body_kind(headers) == BodyKind::Opaque,
            _ => false,
        };
        if !exact {
            each_part(&mut effect.call, &mut |t| self.spread(t), &mut |b| self.spread_body(b));
        }
        if let Reply::Http { headers, body, trailers, .. } = &mut effect.reply {
            self.spread_http(headers, body);
            for (_, value) in trailers {
                self.spread(value);
            }
        }
        effect.key = effect.call.key();
    }
}
