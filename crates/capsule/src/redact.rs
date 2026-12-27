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

use reproit_record::{Body, Call, Capture, Effect, JOB_METHOD, Reply};
use serde_json::Value;

mod cookie;
mod job;
mod pairs;
mod placeholder;
mod shown;
mod spread;
mod text;

use cookie::{blocked_header, cookie_field, is_cookie_field};
use pairs::{BodyKind, body_kind, mask_pairs, percent_decode};
use placeholder::placeholder;
pub(crate) use placeholder::stable_hash;
pub use placeholder::{is_redacted, masked_inbound};
use spread::{Spread, mask_short};
use text::Patterns;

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

    fn run(&self, capture: &mut Capture, key: [u8; 32], issued: BTreeSet<String>) {
        // A job goes through the rules of a request.
        capture.merge_job();
        let mut pass = Pass {
            redactor: self,
            key,
            found: BTreeSet::new(),
            issued,
            alias: BTreeMap::new(),
            spread: Spread::default(),
        };
        // A kept inbound request is still searched, so that its secrets leave the outcome.
        let mut kept_req = (!self.inbound).then(|| capture.request.clone());
        let req = kept_req.as_mut().unwrap_or(&mut capture.request);
        if req.method == JOB_METHOD {
            pass.metadata(&mut req.headers);
        }
        pass.http(&mut req.headers, &mut req.body);
        pass.query(&mut req.target);
        pass.free(&mut req.target);
        if let Some(response) = &mut capture.outcome.response {
            pass.http(&mut response.headers, &mut response.body);
        }
        // Secrets of a kept request stay exact in effects, since replay sends them again.
        let kept = kept_req.map(|r| (inbound_text(&r), pass.found.clone()));
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            if let Reply::Http { headers, body, trailers, .. } = &mut effect.reply {
                pass.http(headers, body);
                pass.headers(trailers);
            }
        }
        // Replay gives recorded values and auth claims to the app as it gives replies, so they
        // are searched the same way and their secrets also leave the calls the app makes.
        let values = capture.ticks.values.values_mut().flatten();
        values.chain(&mut capture.ticks.auth).for_each(|value| pass.value(value));
        let kept_out = |s: &str| kept.as_ref().is_some_and(|(t, f)| t.contains(s) || f.contains(s));
        pass.spread = Spread::new(pass.found.iter().filter(|s| !kept_out(s)));
        if self.inbound {
            let req = &mut capture.request;
            pass.spread_http(&mut req.headers, &mut req.body);
            pass.spread(&mut req.target);
        }
        if let Some(response) = &mut capture.outcome.response {
            pass.spread_http(&mut response.headers, &mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        effects.chain(&mut capture.support).for_each(|effect| pass.effect(effect));
        let values = capture.ticks.values.values_mut().flatten().chain(&mut capture.ticks.auth);
        values.for_each(|value| strings_mut(value, &mut |text| pass.spread(text)));
        // The error text and the assert reason reach Cloud and notices in clear.
        pass.spread = Spread::new(pass.found.iter());
        let (error, reason) = (capture.outcome.error.as_mut(), &mut capture.outcome.capture_reason);
        let error = error.into_iter().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
        for text in error.flatten().chain(reason.as_mut()) {
            pass.spread(text);
            pass.free(text);
        }
        // A frame is a place in the code and part of the fingerprint, so a short match is chance.
        let message = capture.outcome.error.as_mut().map(|e| &mut e.message);
        let texts = message.into_iter().chain(&mut capture.outcome.capture_reason);
        texts.for_each(|text| mask_short(&pass.found, text));
        capture.split_job();
    }

    /// Masks the secret patterns in free text, for example in a failure notice.
    pub fn text(&self, text: &mut String) {
        self.patterns.replace(&self.fields, text, |_| MASK.to_owned());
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
            Ok(mut json) => {
                if blocked_fields(&self.fields, &mut json, &mut |_| MASK.to_owned())
                    && let Ok(masked) = serde_json::to_string(&json)
                {
                    *text = masked;
                }
            }
            Err(_) => *text = mask_pairs(&self.fields, text, |_| MASK.into()),
        }
        self.text(text);
    }
}

fn is_blocked_field(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    fields.iter().any(|f| form.contains(f.as_str()))
}

/// True for a number whose name only mentions a token, such as `token_count` or `token_version`:
/// it counts or describes one. A name that ends in `token` can hold a one-time code, so its number
/// stays a secret, as does one that a field of the user blocks, also a `token` of the user.
fn describes_token(fields: &[String], name: &str, value: &Value) -> bool {
    let form = field_form(name);
    value.is_number()
        && !form.ends_with("token")
        && fields.iter().filter(|f| form.contains(f.as_str())).eq(["token"])
}

/// Rewrites blocked JSON fields in place with `with`. Returns whether anything changed.
fn blocked_fields(
    fields: &[String],
    value: &mut Value,
    with: &mut impl FnMut(&str) -> String,
) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, value) in map.iter_mut() {
                if is_cookie_field(key) {
                    changed |= cookie_field(key, value, with);
                } else if !is_blocked_field(fields, key) {
                    changed |= blocked_fields(fields, value, with);
                } else if !value.is_null()
                    && value.as_str() != Some("")
                    && !describes_token(fields, key, value)
                {
                    let secret = value.as_str().map_or_else(|| value.to_string(), Into::into);
                    *value = Value::String(with(&secret));
                    changed = true;
                }
            }
            changed
        }
        Value::Array(items) => {
            items.iter_mut().fold(false, |acc, v| blocked_fields(fields, v, with) | acc)
        }
        _ => false,
    }
}

/// Calls `text` on the SQL and `body` on the bodies, params, and args of a call. HTTP headers
/// and URLs are not parts: each caller treats them itself.
fn each_part(
    call: &mut Call,
    text: &mut impl FnMut(&mut String),
    body: &mut impl FnMut(&mut Body),
) {
    match call {
        Call::Http { body: b, .. } | Call::Mongo { doc: b, .. } => body(b),
        Call::Postgres { steps } => {
            for step in steps {
                text(&mut step.sql);
                step.params.iter_mut().flatten().for_each(&mut *body);
            }
        }
        Call::Redis { args } => args.iter_mut().for_each(body),
        Call::Mysql { sql, params, .. } => {
            text(sql);
            params.iter_mut().flatten().for_each(body);
        }
        Call::Mssql { sql, params, .. } => {
            text(sql);
            params.iter_mut().filter_map(|p| p.value.as_mut()).for_each(body);
        }
        Call::Nats { subject, payload: b, .. } => {
            text(subject);
            body(b);
        }
        Call::Amqp { exchange, routing_key, body: b, .. } => {
            text(exchange);
            text(routing_key);
            body(b);
        }
        Call::Kafka { records } => {
            for record in records {
                text(&mut record.topic);
                record.key.iter_mut().chain(&mut record.value).for_each(&mut *body);
            }
        }
    }
}

/// The header lists of a call: one for HTTP, NATS, and AMQP, one per record for Kafka.
fn call_headers(call: &mut Call) -> Vec<&mut Vec<(String, String)>> {
    match call {
        Call::Http { headers, .. } | Call::Nats { headers, .. } | Call::Amqp { headers, .. } => {
            vec![headers]
        }
        Call::Kafka { records } => records.iter_mut().map(|r| &mut r.headers).collect(),
        Call::Postgres { .. }
        | Call::Redis { .. }
        | Call::Mysql { .. }
        | Call::Mongo { .. }
        | Call::Mssql { .. } => Vec::new(),
    }
}

/// Calls `f` on every string in `value`, but not on object keys.
fn strings_mut(value: &mut Value, f: &mut impl FnMut(&mut String)) {
    match value {
        Value::String(text) => f(text),
        Value::Array(items) => items.iter_mut().for_each(|v| strings_mut(v, f)),
        Value::Object(map) => map.values_mut().for_each(|v| strings_mut(v, f)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn inbound_text(req: &reproit_record::HttpRequest) -> String {
    let headers = req.headers.iter().map(|(_, v)| v.as_str());
    let body = req.body.as_text().unwrap_or_default();
    headers.chain([req.target.as_str(), body]).collect::<Vec<_>>().join("\n")
}

/// One redaction of one capture: the key, the secrets found so far, and those to spread.
struct Pass<'a> {
    redactor: &'a Redactor,
    key: [u8; 32],
    found: BTreeSet<String>,
    /// The placeholders given out, which a later rule must not take for a secret.
    issued: BTreeSet<String>,
    /// A percent encoded secret and its decoded form, which share one placeholder.
    alias: BTreeMap<String, String>,
    spread: Spread,
}

impl Pass<'_> {
    fn token(&mut self, secret: &str) -> String {
        if self.issued.contains(secret) {
            return secret.to_owned();
        }
        self.found.insert(secret.to_owned());
        let token = placeholder(&self.key, secret);
        self.issued.insert(token.clone());
        token
    }

    /// The placeholder of a query or form value. The app decodes it, so the decoded value is the
    /// secret that later calls hold.
    fn pair_token(&mut self, raw: &str) -> String {
        let secret = percent_decode(raw);
        if secret != raw && !self.issued.contains(raw) {
            self.found.insert(raw.to_owned());
            self.alias.insert(raw.to_owned(), secret.clone());
        }
        self.token(&secret)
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
        redactor.patterns.replace(&redactor.fields, text, |secret| self.token(secret));
    }

    fn spread(&self, text: &mut String) {
        self.spread.apply(text, |secret| {
            placeholder(&self.key, self.alias.get(secret).map_or(secret, String::as_str))
        });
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
