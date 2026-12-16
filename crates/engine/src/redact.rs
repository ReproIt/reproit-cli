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
//! Blocked headers of outbound HTTP calls are never in a key and always get a placeholder.
//! Database, cache, and MongoDB wire bytes and `b64` bodies stay exact: encryption covers them.
//!
//! A placeholder cannot pass real verification. An app that checks a JWT or token in process
//! wraps the check in the shim's verify-auth hook, which records only the claims. Without it the
//! app may answer 401 in replay, and replay then refuses a `fixed` verdict (see
//! `masked_inbound`). `[redact] inbound = false` keeps the inbound request exact.

use std::collections::BTreeSet;

use hmac::{Hmac, Mac};
use regex::{Captures, Regex};
use reproit_record::{Body, Call, Capture, Effect, Reply};
use serde_json::Value;
use sha2::Sha256;

const MASK: &str = "[REDACTED]";
const PLACEHOLDER: &str = "tok_";
/// A shorter secret is replaced only where it was found, never inside other text, where a short
/// value such as the cookie `lang=en` would hit unrelated bytes.
const MIN_SPREAD: usize = 8;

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

/// Patterns for secrets in free text. Group 1, when present, is the secret part of the match.
const PATTERNS: &[&str] = &[
    // Query values of a presigned URL, such as X-Amz-Signature, and URL userinfo.
    r#"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)"#,
    r#"://([^/\s@"']+)@"#,
    r"\breproit_live_[A-Za-z0-9_-]+",
    r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)",
    r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*",
    r"\bAKIA[0-9A-Z]{16}\b",
    r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+",
    r"\bsk-[A-Za-z0-9_-]{8,}",
    // The whole header value after `Cookie:` in free text, such as a failure notice.
    r"(?i)\bcookie:\s*([^\r\n]+)",
    r#"(?i)\b(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*([^\s&;"']+)"#,
];

/// Removes secrets from a capture.
#[derive(Clone, Debug)]
pub struct Redactor {
    headers: Vec<String>,
    fields: Vec<String>,
    patterns: Vec<Regex>,
    inbound: bool,
}

/// True when redaction changed a value of the inbound request, so replay sent the app a request
/// that differs from the one that failed.
#[must_use]
pub fn masked_inbound(capture: &Capture) -> bool {
    let req = &capture.request;
    let changed = |text: &str| text.contains(MASK) || has_placeholder(text);
    req.headers.iter().any(|(_, v)| changed(v))
        || changed(&req.target)
        || req.body.as_text().is_some_and(changed)
}

fn has_placeholder(text: &str) -> bool {
    text.match_indices(PLACEHOLDER).any(|(at, _)| {
        let hex = text.get(at + PLACEHOLDER.len()..at + PLACEHOLDER.len() + 16);
        hex.is_some_and(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    })
}

fn field_form(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '-' | '_' | '.')).flat_map(char::to_lowercase).collect()
}

/// Rewrites every pattern match in `text` with `with(secret)`, keeping any text around group 1.
fn replace_patterns(patterns: &[Regex], text: &mut String, mut with: impl FnMut(&str) -> String) {
    for re in patterns {
        if !re.is_match(text) {
            continue;
        }
        let swap = |caps: &Captures| {
            let (whole, secret) = (&caps[0], caps.get(1).unwrap_or_else(|| caps.get(0).unwrap()));
            let start = secret.start() - caps.get(0).map_or(0, |m| m.start());
            let end = start + secret.len();
            format!("{}{}{}", &whole[..start], with(secret.as_str()), &whole[end..])
        };
        *text = re.replace_all(text, swap).into_owned();
    }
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
            patterns: PATTERNS.iter().map(|re| Regex::new(re).expect("built-in pattern")).collect(),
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
    pub fn redact(&self, capture: &mut Capture) {
        let mut key = [0u8; 32];
        crate::os_random(&mut key);
        let mut pass = Pass { redactor: self, key, found: BTreeSet::new(), spread: Vec::new() };
        // A kept inbound request is still searched, so that its secrets leave the outcome.
        let mut kept_req = (!self.inbound).then(|| capture.request.clone());
        let req = kept_req.as_mut().unwrap_or(&mut capture.request);
        pass.headers(&mut req.headers);
        pass.body(&mut req.body);
        pass.free(&mut req.target);
        if let Some(response) = &mut capture.outcome.response {
            pass.headers(&mut response.headers);
            pass.body(&mut response.body);
        }
        // Secrets of a kept request stay exact in effects, since replay sends them again.
        let kept = kept_req.map(|r| (inbound_text(&r), pass.found.clone()));
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            if let Reply::Http { headers, body, .. } = &mut effect.reply {
                pass.headers(headers);
                pass.body(body);
            }
        }
        // Replay gives recorded values to the app as it gives replies, so they are searched
        // the same way and their secrets also leave the calls the app makes with them.
        let values = capture.ticks.values.values_mut().flatten();
        values.for_each(|value| pass.value(value));
        let kept_out = |s: &str| kept.as_ref().is_some_and(|(t, f)| t.contains(s) || f.contains(s));
        pass.spread = pass.longest_first(|s| !kept_out(s));
        if self.inbound {
            let req = &mut capture.request;
            pass.spread_headers(&mut req.headers);
            pass.spread_body(&mut req.body);
            pass.spread(&mut req.target);
        }
        if let Some(response) = &mut capture.outcome.response {
            pass.spread_headers(&mut response.headers);
            pass.spread_body(&mut response.body);
        }
        let effects = capture.effects.iter_mut().chain(&mut capture.boot);
        for effect in effects.chain(&mut capture.support) {
            pass.effect(effect);
        }
        let values = capture.ticks.values.values_mut().flatten();
        values.for_each(|value| strings_mut(value, &mut |text| pass.spread(text)));
        // The error text and the assert reason reach Cloud and notices in clear.
        pass.spread = pass.longest_first(|_| true);
        let (error, reason) = (capture.outcome.error.as_mut(), &mut capture.outcome.capture_reason);
        let error = error.into_iter().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
        for text in error.flatten().chain(reason.as_mut()) {
            pass.spread(text);
            pass.free(text);
        }
    }

    /// Masks the secret patterns in free text, for example in a failure notice.
    pub fn text(&self, text: &mut String) {
        replace_patterns(&self.patterns, text, |_| MASK.to_owned());
    }

    /// Masks the secrets of a call that is shown, not replayed, such as a divergence: blocked
    /// headers, blocked JSON, query, and form fields, and secret patterns. Live calls are not
    /// redacted at record time, so this is the last step before a person or a log sees one.
    /// The key stays as it is, so the output still names the call.
    pub fn mask_call(&self, call: &mut Call) {
        match call {
            Call::Http { url, headers, body, .. } => {
                for (name, value) in headers.iter_mut() {
                    let name = name.to_ascii_lowercase();
                    if self.headers.contains(&name) {
                        *value = blocked_header(&name, value, &mut |_| MASK.to_owned());
                    } else {
                        self.text(value);
                    }
                }
                if let Some((path, query)) = url.split_once('?') {
                    *url = format!("{path}?{}", self.mask_pairs(query));
                }
                self.text(url);
                self.mask_body(body);
            }
            Call::Postgres { steps } => {
                for step in steps {
                    self.text(&mut step.sql);
                    step.params.iter_mut().flatten().for_each(|p| self.mask_body(p));
                }
            }
            Call::Redis { args } => args.iter_mut().for_each(|a| self.mask_body(a)),
            Call::Mysql { sql, params, .. } => {
                self.text(sql);
                params.iter_mut().flatten().for_each(|p| self.mask_body(p));
            }
            Call::Mongo { doc, .. } => self.mask_body(doc),
        }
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
            Err(_) => *text = self.mask_pairs(text),
        }
        self.text(text);
    }

    /// `name=value` pairs joined by `&` (a query or a form body) with blocked values masked.
    fn mask_pairs(&self, pairs: &str) -> String {
        let pair = |pair: &str| match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() && is_blocked_field(&self.fields, name) => {
                format!("{name}={MASK}")
            }
            _ => pair.to_owned(),
        };
        pairs.split('&').map(pair).collect::<Vec<_>>().join("&")
    }
}

/// The value of a blocked header with each secret part rewritten by `with`: cookie values, the
/// first pair of a `set-cookie`, the credential after an auth scheme, or else the whole value.
fn blocked_header(name: &str, value: &str, with: &mut impl FnMut(&str) -> String) -> String {
    match name {
        "cookie" => value.split(';').map(|p| cookie(p, with)).collect::<Vec<_>>().join(";"),
        "set-cookie" => match value.split_once(';') {
            Some((pair, attrs)) => format!("{};{attrs}", cookie(pair, with)),
            None => cookie(value, with),
        },
        _ => match value.split_once(' ') {
            Some((scheme, cred))
                if scheme.bytes().all(|b| b.is_ascii_alphabetic()) && !cred.trim().is_empty() =>
            {
                format!("{scheme} {}", with(cred.trim()))
            }
            _ => with(value),
        },
    }
}

fn cookie(pair: &str, with: &mut impl FnMut(&str) -> String) -> String {
    match pair.split_once('=') {
        Some((name, value)) if !value.trim().is_empty() => format!("{name}={}", with(value.trim())),
        _ => pair.to_owned(),
    }
}

fn is_blocked_field(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    fields.iter().any(|f| form.contains(f.as_str()))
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
                if !is_blocked_field(fields, key) {
                    changed |= blocked_fields(fields, value, with);
                } else if !value.is_null() && value.as_str() != Some("") {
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
    spread: Vec<String>,
}

impl Pass<'_> {
    /// Found secrets to spread, longest first, so that a secret that holds another goes whole.
    fn longest_first(&self, keep: impl Fn(&str) -> bool) -> Vec<String> {
        let found = self.found.iter().filter(|s| s.len() >= MIN_SPREAD && keep(s));
        let mut spread: Vec<String> = found.cloned().collect();
        spread.sort_by_key(|s| std::cmp::Reverse(s.len()));
        spread
    }

    fn token(&mut self, secret: &str) -> String {
        self.found.insert(secret.to_owned());
        placeholder(&self.key, secret)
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

    fn body(&mut self, body: &mut Body) {
        let Body::Text(text) = body else { return };
        if let Ok(mut json) = serde_json::from_str::<Value>(text)
            && self.json(&mut json)
            && let Ok(redacted) = serde_json::to_string(&json)
        {
            *text = redacted;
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
        replace_patterns(&redactor.patterns, text, |secret| self.token(secret));
    }

    fn spread(&self, text: &mut String) {
        for secret in &self.spread {
            if text.contains(secret.as_str()) {
                *text = text.replace(secret.as_str(), &placeholder(&self.key, secret));
            }
        }
    }

    fn spread_headers(&self, headers: &mut [(String, String)]) {
        for (_, value) in headers {
            self.spread(value);
        }
    }

    fn spread_body(&self, body: &mut Body) {
        if let Body::Text(text) = body {
            self.spread(text);
        }
    }

    /// Spreads into every text field of the effect, places blocked outbound HTTP headers, and
    /// computes the key again, since a keyed field may now hold a placeholder.
    fn effect(&mut self, effect: &mut Effect) {
        match &mut effect.call {
            Call::Http { url, headers, body, .. } => {
                self.headers(headers);
                self.spread_headers(headers);
                self.spread(url);
                self.spread_body(body);
            }
            Call::Postgres { steps } => {
                for step in steps {
                    self.spread(&mut step.sql);
                    step.params.iter_mut().flatten().for_each(|p| self.spread_body(p));
                }
            }
            Call::Redis { args } => args.iter_mut().for_each(|a| self.spread_body(a)),
            Call::Mysql { sql, params, .. } => {
                self.spread(sql);
                params.iter_mut().flatten().for_each(|p| self.spread_body(p));
            }
            Call::Mongo { .. } => {}
        }
        if let Reply::Http { headers, body, .. } = &mut effect.reply {
            self.spread_headers(headers);
            self.spread_body(body);
        }
        effect.key = effect.call.key();
    }
}

/// `tok_` and the first 8 bytes of HMAC-SHA256(key, secret), in hex.
fn placeholder(key: &[u8; 32], secret: &str) -> String {
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    mac.update(secret.as_bytes());
    format!("{PLACEHOLDER}{}", hex::encode(&mac.finalize().into_bytes()[..8]))
}

/// A hash of redacted text that is the same under every per-capture key of the placeholders.
pub(crate) fn stable_hash(text: &str) -> String {
    let placeholders = Regex::new(r"tok_[0-9a-f]{16}").expect("fixed pattern");
    let text = placeholders.replace_all(text, PLACEHOLDER);
    hex::encode(&<Sha256 as sha2::Digest>::digest(text.as_bytes())[..6])
}
