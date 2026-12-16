//! Record-time redaction, ported from `reproit-engine` (`redact.rs`) for HTTP-only captures:
//! the same lists and patterns, and the same `tok_<16 hex>` HMAC placeholders under a key
//! that lives for one capture. Found secrets spread into the effects, and their keys are
//! computed again. The inbound request is always redacted.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use regex::{Captures, Regex};
use serde_json::Value;
use sha2::Sha256;

use super::model::{Body, Call, Capture, Effect, Reply};

const MASK: &str = "[REDACTED]";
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

const PATTERNS: &[&str] = &[
    r#"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)"#,
    r#"://([^/\s@"']+)@"#,
    r"\breproit_live_[A-Za-z0-9_-]+",
    r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)",
    r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*",
    r"\bAKIA[0-9A-Z]{16}\b",
    r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+",
    r"\bsk-[A-Za-z0-9_-]{8,}",
    r"(?i)\bcookie:\s*([^\r\n]+)",
    r#"(?i)\b(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*([^\s&;"']+)"#,
];

fn patterns() -> &'static [Regex] {
    static COMPILED: OnceLock<Vec<Regex>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        PATTERNS.iter().map(|re| Regex::new(re).expect("built-in pattern")).collect()
    })
}

/// Rewrites every pattern match in `text` with `with(secret)`. Group 1, when present, is the
/// secret part of the match.
fn replace_patterns(text: &mut String, mut with: impl FnMut(&str) -> String) {
    for re in patterns() {
        if !re.is_match(text) {
            continue;
        }
        let swap = |caps: &Captures| {
            let whole = caps.get(0).expect("group 0");
            let secret = caps.get(1).unwrap_or(whole);
            let (start, end) = (secret.start() - whole.start(), secret.end() - whole.start());
            let whole = whole.as_str();
            format!("{}{}{}", &whole[..start], with(secret.as_str()), &whole[end..])
        };
        *text = re.replace_all(text, swap).into_owned();
    }
}

/// Masks secret patterns in free text, for the metadata.
pub fn mask_text(text: &mut String) {
    replace_patterns(text, |_| MASK.to_owned());
}

/// A hash of redacted text that is the same under every per-capture key of the placeholders.
pub fn stable_hash(text: &str) -> String {
    let placeholders = Regex::new(r"tok_[0-9a-f]{16}").expect("fixed pattern");
    let text = placeholders.replace_all(text, "tok_");
    hex::encode(&<Sha256 as sha2::Digest>::digest(text.as_bytes())[..6])
}

fn field_form(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '-' | '_' | '.')).flat_map(char::to_lowercase).collect()
}

fn is_blocked_field(name: &str) -> bool {
    let form = field_form(name);
    FIELDS.iter().any(|f| form.contains(f))
}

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

fn blocked_fields(value: &mut Value, with: &mut impl FnMut(&str) -> String) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, value) in map.iter_mut() {
                if !is_blocked_field(key) {
                    changed |= blocked_fields(value, with);
                } else if !value.is_null() && value.as_str() != Some("") {
                    let secret = value.as_str().map_or_else(|| value.to_string(), Into::into);
                    *value = Value::String(with(&secret));
                    changed = true;
                }
            }
            changed
        }
        Value::Array(items) => items.iter_mut().fold(false, |acc, v| blocked_fields(v, with) | acc),
        _ => false,
    }
}

fn strings_mut(value: &mut Value, f: &mut impl FnMut(&mut String)) {
    match value {
        Value::String(text) => f(text),
        Value::Array(items) => items.iter_mut().for_each(|v| strings_mut(v, f)),
        Value::Object(map) => map.values_mut().for_each(|v| strings_mut(v, f)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

struct Pass {
    key: [u8; 32],
    found: BTreeSet<String>,
    spread: Vec<String>,
}

impl Pass {
    fn placeholder(&self, secret: &str) -> String {
        let mut mac = <Hmac<Sha256>>::new_from_slice(&self.key).expect("HMAC takes any key size");
        mac.update(secret.as_bytes());
        format!("tok_{}", hex::encode(&mac.finalize().into_bytes()[..8]))
    }

    /// Found secrets to spread, longest first, so that a secret that holds another goes whole.
    fn longest_first(&self, keep: impl Fn(&str) -> bool) -> Vec<String> {
        let found = self.found.iter().filter(|s| s.len() >= MIN_SPREAD && keep(s));
        let mut spread: Vec<String> = found.cloned().collect();
        spread.sort_by_key(|s| std::cmp::Reverse(s.len()));
        spread
    }

    fn token(&mut self, secret: &str) -> String {
        self.found.insert(secret.to_owned());
        self.placeholder(secret)
    }

    fn headers(&mut self, headers: &mut [(String, String)]) {
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if HEADERS.contains(&name.as_str()) {
                *value = blocked_header(&name, value, &mut |secret| self.token(secret));
            } else {
                self.free(value);
            }
        }
    }

    fn body(&mut self, body: &mut Body) {
        let Body::Text(text) = body else { return };
        if let Ok(mut json) = serde_json::from_str::<Value>(text)
            && blocked_fields(&mut json, &mut |secret| self.token(secret))
            && let Ok(redacted) = serde_json::to_string(&json)
        {
            *text = redacted;
        }
        self.free(text);
    }

    fn free(&mut self, text: &mut String) {
        replace_patterns(text, |secret| self.token(secret));
    }

    fn spread(&self, text: &mut String) {
        for secret in &self.spread {
            if text.contains(secret.as_str()) {
                *text = text.replace(secret.as_str(), &self.placeholder(secret));
            }
        }
    }

    fn spread_http(&self, headers: &mut [(String, String)], body: &mut Body) {
        for (_, value) in headers.iter_mut() {
            self.spread(value);
        }
        self.spread_body(body);
    }

    fn spread_body(&self, body: &mut Body) {
        if let Body::Text(text) = body {
            self.spread(text);
        }
    }

    /// Places blocked outbound headers, spreads into every text field, and computes the key
    /// again, since a keyed field may now hold a placeholder.
    fn effect(&mut self, effect: &mut Effect) {
        let Call::Http { url, headers, body, .. } = &mut effect.call;
        self.headers(headers);
        for (_, value) in headers.iter_mut() {
            self.spread(value);
        }
        self.spread(url);
        self.spread_body(body);
        let Reply::Http { headers, body, .. } = &mut effect.reply;
        self.spread_http(headers, body);
        effect.key = effect.call.key();
    }
}

/// Replaces the secrets of `capture` with placeholders under `key`.
pub fn redact(capture: &mut Capture, key: [u8; 32]) {
    let mut pass = Pass { key, found: BTreeSet::new(), spread: Vec::new() };
    let req = &mut capture.request;
    pass.headers(&mut req.headers);
    pass.body(&mut req.body);
    pass.free(&mut req.target);
    for effect in &mut capture.effects {
        let Reply::Http { headers, body, .. } = &mut effect.reply;
        pass.headers(headers);
        pass.body(body);
    }
    for value in capture.ticks.values.values_mut().flatten() {
        blocked_fields(value, &mut |secret| pass.token(secret));
        strings_mut(value, &mut |text| pass.free(text));
    }
    pass.spread = pass.longest_first(|_| true);
    let req = &mut capture.request;
    pass.spread_http(&mut req.headers, &mut req.body);
    pass.spread(&mut req.target);
    capture.effects.iter_mut().for_each(|effect| pass.effect(effect));
    for value in capture.ticks.values.values_mut().flatten() {
        strings_mut(value, &mut |text| pass.spread(text));
    }
    // The error text and the assert reason reach Cloud and notices in clear.
    pass.spread = pass.longest_first(|_| true);
    let (error, reason) = (capture.outcome.error.as_mut(), &mut capture.outcome.capture_reason);
    let error = error.into_iter().flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]);
    for text in error.flatten().chain(reason.as_mut()) {
        pass.spread(text);
        pass.free(text);
    }
}
