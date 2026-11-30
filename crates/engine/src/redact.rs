//! Redaction runs before a capture is written or sent.
//!
//! Effect results have the SDK wire shape `{"ok": ...}` or `{"error": ...}`.
//!
//! A secret is replaced by a mask: a stable keyed digest of its value. The
//! same secret gets the same mask everywhere in the capture, so replay still
//! matches: the app receives the mask as input, passes it on, and makes the
//! same masked calls. A mask keeps the shape of its value (an email stays an
//! email, a URL stays a URL), so input validation in the app still passes.
//!
//! Secrets come from:
//! - the values of the credential headers (`SECRET_HEADERS`),
//! - the `[redact] fields` JSON paths in bodies, and the same field names in
//!   database and cache results,
//! - environment values and the passwords in connection URLs.

use std::collections::BTreeSet;

use hmac::{Hmac, KeyInit, Mac};
use reproit_record::config::JsonPath;
use reproit_record::effect::is_secret_header;
use reproit_record::{Body, Call, Capture, EffectKind, Input, Operation, Outcome, digest};
use serde_json::Value;
use sha2::Sha256;

const MASK_PREFIX: &str = "redacted-";
const MASK_DOMAIN: &str = "@redacted.invalid";
const MASK_HEX_CHARS: usize = 32;
/// Shorter values are not replaced inside other text: a short value such as
/// `1` or `true` would match unrelated text.
const MIN_SCRUB_CHARS: usize = 4;
/// Environment variables that hold no secret and that frameworks branch on.
/// Replay returns their recorded value, not a mask, so a framework behaves the
/// same (Express checks `NODE_ENV`).
pub const PLAIN_ENV: &[&str] = &["NODE_ENV", "RUST_LOG", "TZ"];

/// True when `text` is a mask that this module made.
pub fn is_masked(text: &str) -> bool {
    let body = match text.split_once("://") {
        Some((scheme, rest)) if !scheme.is_empty() => match rest.strip_suffix(".invalid") {
            Some(host) => host,
            None => return false,
        },
        _ => text.strip_suffix(MASK_DOMAIN).unwrap_or(text),
    };
    body.strip_prefix(MASK_PREFIX).is_some_and(|hex| {
        hex.len() == MASK_HEX_CHARS && hex.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// The digest of a secret crypto input or key. A masked value stays as it is,
/// so replay (which only sees masks) computes the same digest as record after
/// redaction.
pub fn crypto_digest(input: &[u8]) -> String {
    match std::str::from_utf8(input) {
        Ok(text) if is_masked(text) => text.to_owned(),
        _ => digest(input),
    }
}

pub struct Redactor {
    key: [u8; 32],
    fields: Vec<JsonPath>,
    keep_env: Vec<String>,
}

impl Redactor {
    /// A redactor with a new random key. Masks are stable within a process.
    pub fn new(fields: Vec<JsonPath>, keep_env: Vec<String>) -> Redactor {
        let mut key = [0_u8; 32];
        // Without OS randomness a fixed key still masks every value. Masks are
        // then guessable by brute force, which is weaker but never unsafe for
        // the app.
        let _ = getrandom::fill(&mut key);
        Redactor {
            key,
            fields,
            keep_env,
        }
    }

    pub fn with_key(key: [u8; 32], fields: Vec<JsonPath>) -> Redactor {
        Redactor {
            key,
            fields,
            keep_env: Vec::new(),
        }
    }

    /// The mask of `secret`. It keeps the shape of emails and URLs.
    pub fn mask(&self, secret: &str) -> String {
        if is_masked(secret) {
            return secret.to_owned();
        }
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.key)
            .expect("HMAC accepts any key length");
        mac.update(secret.as_bytes());
        let hex = hex::encode(mac.finalize().into_bytes());
        let name = format!("{MASK_PREFIX}{}", &hex[..MASK_HEX_CHARS]);
        if let Some((scheme, _)) = secret.split_once("://")
            && !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+')
        {
            return format!("{scheme}://{name}.invalid");
        }
        if looks_like_email(secret) {
            return format!("{name}{MASK_DOMAIN}");
        }
        name
    }

    /// Returns the capture with every secret masked.
    pub fn redact(&self, mut capture: Capture) -> Capture {
        let mut secrets = Secrets::default();
        for operation in operations_mut(&mut capture) {
            self.mask_paths_and_collect(operation, &mut secrets);
        }
        let mut expected = std::mem::replace(&mut capture.expected, empty_outcome());
        self.mask_outcome(&mut expected, &mut secrets);
        let scrub = secrets.into_scrub(self);
        for operation in operations_mut(&mut capture) {
            scrub.operation(operation);
        }
        scrub.outcome(&mut expected);
        capture.expected = expected;
        capture
    }

    /// Masks the configured body paths and secret headers in place, and
    /// collects every secret value for the scrub pass.
    fn mask_paths_and_collect(&self, operation: &mut Operation, secrets: &mut Secrets) {
        if let Input::Http { headers, body, .. } = &mut operation.input {
            self.mask_headers(headers, secrets);
            self.mask_body(body, secrets);
        }
        self.mask_outcome(&mut operation.outcome, secrets);
        for effect in &mut operation.effects {
            match &mut effect.call {
                Call::Http { headers, body, .. } => {
                    self.mask_headers(headers, secrets);
                    self.mask_body(body, secrets);
                    self.mask_http_result(&mut effect.result, secrets);
                }
                Call::Database { .. } | Call::Cache { .. } => {
                    self.mask_result_fields(&mut effect.result, secrets);
                }
                Call::Env { name }
                    if !PLAIN_ENV.contains(&name.as_str()) && !self.keep_env.contains(name) =>
                {
                    mask_env_result(self, &mut effect.result, secrets);
                }
                _ => {}
            }
        }
    }

    fn mask_outcome(&self, outcome: &mut Outcome, secrets: &mut Secrets) {
        self.mask_headers(&mut outcome.headers, secrets);
        self.mask_body(&mut outcome.body, secrets);
    }

    fn mask_headers(&self, headers: &mut [(String, String)], secrets: &mut Secrets) {
        for (name, value) in headers.iter_mut() {
            if is_secret_header(name) {
                for secret in header_secrets(name, value) {
                    secrets.add(&secret);
                    *value = value.replace(&secret, &self.mask(&secret));
                }
            }
        }
    }

    fn mask_body(&self, body: &mut Body, secrets: &mut Secrets) {
        if let Body::Json { value } = body {
            for path in &self.fields {
                path.visit_mut(value, &mut |found| self.mask_value(found, secrets));
            }
        }
    }

    fn mask_http_result(&self, result: &mut Value, secrets: &mut Secrets) {
        let Some(result) = result.get_mut("ok") else {
            return;
        };
        if let Some(Value::Array(headers)) = result.get_mut("headers") {
            for pair in headers.iter_mut() {
                if let Some([Value::String(name), Value::String(value)]) =
                    pair.as_array_mut().map(Vec::as_mut_slice)
                    && is_secret_header(name)
                {
                    for secret in header_secrets(name, value) {
                        secrets.add(&secret);
                        *value = value.replace(&secret, &self.mask(&secret));
                    }
                }
            }
        }
        if let Some(body) = result.get_mut("body")
            && let Ok(mut parsed) = serde_json::from_value::<Body>(body.clone())
        {
            self.mask_body(&mut parsed, secrets);
            *body = serde_json::to_value(parsed).unwrap_or(Value::Null);
        }
    }

    /// Database rows and cache values have no fixed shape, so a field rule
    /// applies to its field name at any depth.
    fn mask_result_fields(&self, result: &mut Value, secrets: &mut Secrets) {
        for name in self.fields.iter().filter_map(JsonPath::last_field) {
            let any_depth = JsonPath::try_from(format!("$..{name}"));
            if let Ok(path) = any_depth {
                path.visit_mut(result, &mut |found| self.mask_value(found, secrets));
            }
        }
    }

    fn mask_value(&self, value: &mut Value, secrets: &mut Secrets) {
        let text = match &*value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Null => return,
            other => other.to_string(),
        };
        secrets.add(&text);
        *value = Value::String(self.mask(&text));
    }
}

fn mask_env_result(redactor: &Redactor, result: &mut Value, secrets: &mut Secrets) {
    if let Some(Value::String(text)) = result.get_mut("ok").and_then(|ok| ok.get_mut("value")) {
        secrets.add_env(text);
        for password in url_passwords(text) {
            secrets.add(&password);
        }
        *text = redactor.mask(text);
    }
}

/// The secret parts of a credential header: the token after the scheme in
/// `authorization`, and each cookie value in `cookie` and `set-cookie`.
fn header_secrets(name: &str, value: &str) -> Vec<String> {
    let name = name.to_ascii_lowercase();
    let parts: Vec<String> = match name.as_str() {
        "cookie" => value
            .split(';')
            .filter_map(|pair| pair.split_once('=').map(|(_, v)| v.trim().to_owned()))
            .collect(),
        "set-cookie" => value
            .split(';')
            .next()
            .and_then(|pair| pair.split_once('='))
            .map(|(_, v)| vec![v.trim().to_owned()])
            .unwrap_or_default(),
        "authorization" | "proxy-authorization" => match value.split_once(' ') {
            Some((_, token)) => vec![token.trim().to_owned()],
            None => vec![value.to_owned()],
        },
        _ => vec![value.to_owned()],
    };
    parts
        .into_iter()
        .filter(|part| !part.is_empty() && !is_masked(part))
        .collect()
}

fn url_passwords(text: &str) -> Vec<String> {
    let Some((_, rest)) = text.split_once("://") else {
        return Vec::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority
        .rsplit_once('@')
        .and_then(|(userinfo, _)| userinfo.split_once(':'))
        .map(|(_, password)| vec![password.to_owned()])
        .unwrap_or_default()
}

fn looks_like_email(text: &str) -> bool {
    text.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && domain.contains('.') && !domain.contains(char::is_whitespace)
    })
}

fn empty_outcome() -> Outcome {
    Outcome::new(0, Vec::new(), Body::Empty, None)
}

fn operations_mut(capture: &mut Capture) -> impl Iterator<Item = &mut Operation> {
    std::iter::once(&mut capture.startup)
        .chain(capture.prefix.iter_mut())
        .chain(std::iter::once(&mut capture.target))
        .chain(capture.children.iter_mut())
}

#[derive(Default)]
struct Secrets {
    /// Replaced everywhere in the capture.
    everywhere: BTreeSet<String>,
    /// Environment values. They are replaced only inside dependency calls
    /// and results, because a short value such as a bucket name can also be a
    /// word in a request path.
    env: BTreeSet<String>,
}

impl Secrets {
    fn add(&mut self, text: &str) {
        if !text.is_empty() && !is_masked(text) {
            self.everywhere.insert(text.to_owned());
        }
    }

    fn add_env(&mut self, text: &str) {
        if !text.is_empty() && !is_masked(text) {
            self.env.insert(text.to_owned());
        }
    }

    fn into_scrub(self, redactor: &Redactor) -> Scrub {
        let pairs = |set: &BTreeSet<String>| {
            let mut pairs: Vec<(String, String)> =
                set.iter().map(|s| (s.clone(), redactor.mask(s))).collect();
            // Longer secrets first, so a secret that contains another one is
            // replaced whole.
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            pairs
        };
        let everywhere = pairs(&self.everywhere);
        let mut in_effects = pairs(&self.everywhere.union(&self.env).cloned().collect());
        in_effects.retain(|(secret, _)| secret.chars().count() >= MIN_SCRUB_CHARS);
        let digests = self
            .everywhere
            .union(&self.env)
            .map(|secret| (digest(secret.as_bytes()), redactor.mask(secret)))
            .collect();
        Scrub {
            everywhere: everywhere
                .into_iter()
                .filter(|(secret, _)| secret.chars().count() >= MIN_SCRUB_CHARS)
                .collect(),
            in_effects,
            digests,
        }
    }
}

struct Scrub {
    everywhere: Vec<(String, String)>,
    in_effects: Vec<(String, String)>,
    /// Plain digests of secrets, as the SDK puts them in crypto calls, mapped
    /// to masks.
    digests: std::collections::BTreeMap<String, String>,
}

impl Scrub {
    fn operation(&self, operation: &mut Operation) {
        if let Input::Http {
            path,
            headers,
            body,
            ..
        } = &mut operation.input
        {
            *path = replace_all(path, &self.everywhere);
            scrub_headers(headers, &self.everywhere);
            scrub_body(body, &self.everywhere);
        }
        if let Input::Job { message } = &mut operation.input {
            scrub_value(message, &self.everywhere);
        }
        self.outcome(&mut operation.outcome);
        for effect in &mut operation.effects {
            self.call(&mut effect.call);
            if !matches!(effect.kind(), EffectKind::Random | EffectKind::Clock) {
                scrub_value(&mut effect.result, &self.in_effects);
            }
            effect.call_key = effect.call.key();
        }
    }

    fn outcome(&self, outcome: &mut Outcome) {
        scrub_headers(&mut outcome.headers, &self.everywhere);
        scrub_body(&mut outcome.body, &self.everywhere);
        outcome.body_digest = outcome.body.digest();
    }

    fn call(&self, call: &mut Call) {
        let pairs = &self.in_effects;
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                *url = replace_all(url, pairs);
                scrub_headers(headers, pairs);
                scrub_body(body, pairs);
            }
            Call::Database { params, .. } => params.iter_mut().for_each(|v| scrub_value(v, pairs)),
            Call::Cache { args, .. } => args.iter_mut().for_each(|v| scrub_value(v, pairs)),
            Call::Crypto {
                input_digest,
                key_digest,
                ..
            } => {
                for digest in [input_digest, key_digest] {
                    if let Some(mask) = self.digests.get(digest.as_str()) {
                        digest.clone_from(mask);
                    }
                }
            }
            Call::Clock { .. }
            | Call::Random { .. }
            | Call::Timer { .. }
            | Call::Env { .. }
            | Call::Spawn { .. } => {}
        }
    }
}

fn replace_all(text: &str, pairs: &[(String, String)]) -> String {
    let mut out = text.to_owned();
    for (secret, mask) in pairs {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), mask);
        }
    }
    out
}

fn scrub_headers(headers: &mut [(String, String)], pairs: &[(String, String)]) {
    for (_, value) in headers.iter_mut() {
        *value = replace_all(value, pairs);
    }
}

fn scrub_body(body: &mut Body, pairs: &[(String, String)]) {
    match body {
        Body::Json { value } => scrub_value(value, pairs),
        Body::Text { text } => *text = replace_all(text, pairs),
        Body::Empty | Body::Base64 { .. } | Body::Digest { .. } => {}
    }
}

fn scrub_value(value: &mut Value, pairs: &[(String, String)]) {
    match value {
        Value::String(text) => *text = replace_all(text, pairs),
        Value::Array(items) => items.iter_mut().for_each(|item| scrub_value(item, pairs)),
        Value::Object(map) => map.values_mut().for_each(|item| scrub_value(item, pairs)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::{Effect, encode_capture};
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};

    fn redactor() -> Redactor {
        let fields = ["$.email", "$.password", "$.token"]
            .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
            .to_vec();
        Redactor::with_key([7; 32], fields)
    }

    #[test]
    fn masks_keep_shape_and_are_recognized() {
        let redactor = redactor();
        let email = redactor.mask("alice@example.com");
        assert!(email.ends_with("@redacted.invalid") && is_masked(&email));
        let url = redactor.mask("postgres://u:p@db/todo");
        assert!(url.starts_with("postgres://redacted-") && is_masked(&url));
        let token = redactor.mask("eyJhbGciOi.payload.sig");
        assert!(token.starts_with("redacted-") && is_masked(&token));
        assert_eq!(redactor.mask(&token), token);
        assert!(!is_masked("redacted-xyz"));
        assert_eq!(crypto_digest(token.as_bytes()), token);
        assert_eq!(crypto_digest(b"plain"), digest(b"plain"));
    }

    #[test]
    fn secrets_are_masked_everywhere_and_capture_stays_valid() {
        let email = "alice@example.com";
        let token = "eyJhbGciOiJIUzI1NiJ9.e30.c2ln";
        let mut input = http_input(
            "POST",
            "/login",
            json!({"email": email, "password": "hunter22"}),
        );
        if let Input::Http { headers, .. } = &mut input {
            headers.push(("authorization".into(), format!("Bearer {token}")));
        }
        let effects = vec![
            Effect::new(
                0,
                Call::Database {
                    sql: "SELECT * FROM users WHERE email = $1".into(),
                    params: vec![json!(email)],
                },
                json!({"rows": [{"id": 1, "email": email}]}),
            ),
            Effect::new(
                1,
                Call::Env {
                    name: "JWT_SECRET".into(),
                },
                json!({"ok": {"value": "jwt-key-1"}}),
            ),
            Effect::new(
                2,
                Call::Crypto {
                    op: "jwt_verify".into(),
                    input_digest: digest(token.as_bytes()),
                    key_digest: digest(b"jwt-key-1"),
                },
                json!({"ok": true}),
            ),
        ];
        let capture = capture_with(input, effects, json!({"token": token, "email": email}));
        let redacted = redactor().redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        for secret in [email, token, "hunter22", "jwt-key-1"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        let Call::Crypto {
            input_digest,
            key_digest,
            ..
        } = &redacted.target.effects[2].call
        else {
            panic!("crypto call expected");
        };
        assert_eq!(input_digest, &redactor().mask(token));
        assert_eq!(key_digest, &redactor().mask("jwt-key-1"));
    }

    #[test]
    fn env_values_are_not_replaced_in_request_paths() {
        let input = http_input("GET", "/todos/1/attachments", Value::Null);
        let effects = vec![
            Effect::new(
                0,
                Call::Env {
                    name: "S3_BUCKET".into(),
                },
                json!({"ok": {"value": "attachments"}}),
            ),
            Effect::new(
                1,
                Call::Http {
                    method: "GET".into(),
                    url: "http://s3.local/attachments/k".into(),
                    headers: vec![],
                    body: Body::Empty,
                },
                json!({"ok": {"status": 200}}),
            ),
        ];
        let redacted = redactor().redact(capture_with(input, effects, Value::Null));
        let Input::Http { path, .. } = &redacted.target.input else {
            panic!("http input expected");
        };
        assert_eq!(path, "/todos/1/attachments");
        let Call::Http { url, .. } = &redacted.target.effects[1].call else {
            panic!("http call expected");
        };
        assert!(!url.contains("/attachments/"), "{url}");
    }

    #[test]
    fn url_password_is_a_secret() {
        assert_eq!(
            url_passwords("postgres://todo:pw-123@db:5432/x"),
            ["pw-123"]
        );
        assert_eq!(url_passwords("http://host/path"), Vec::<String>::new());
    }
}
