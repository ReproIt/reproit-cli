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
//!
//! The journal is redacted one record at a time (`journal.rs`).

use std::collections::BTreeSet;
use std::iter::once;
use std::sync::RwLock;

use hmac::{Hmac, KeyInit, Mac};
use reproit_record::config::JsonPath;
use reproit_record::effect::is_secret_header;
use reproit_record::{Body, Call, Capture, EffectKind, Input, Operation, Outcome, digest};
use serde_json::Value;
use sha2::Sha256;

use self::journal::Journaled;

mod journal;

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
        Some((scheme, rest)) if !scheme.is_empty() => rest.strip_suffix(".invalid").unwrap_or(""),
        _ => text.strip_suffix(MASK_DOMAIN).unwrap_or(text),
    };
    body.strip_prefix(MASK_PREFIX).is_some_and(|hex| {
        hex.len() == MASK_HEX_CHARS && hex.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// The digest of a secret crypto input or key. A mask stays as it is, so
/// replay (which only sees masks) computes the digest that record redacted.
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
    journaled: RwLock<Journaled>,
}

impl Redactor {
    /// A redactor with a new random key. Masks are stable within a process.
    pub fn new(fields: Vec<JsonPath>, keep_env: Vec<String>) -> Redactor {
        let mut key = [0_u8; 32];
        // Without OS randomness a fixed key still masks every value. Masks are
        // then guessable by brute force: weaker, but never unsafe for the app.
        let _ = getrandom::fill(&mut key);
        let journaled = RwLock::new(Journaled::new(&fields));
        Redactor {
            key,
            fields,
            keep_env,
            journaled,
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
        let scheme_char = |c: char| c.is_ascii_alphanumeric() || c == '+';
        if let Some((scheme, _)) = secret.split_once("://")
            && !scheme.is_empty()
            && scheme.chars().all(scheme_char)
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
        // First the rule-based masks, which also collect every secret value.
        let mut secrets = Secrets::default();
        for operation in operations_mut(&mut capture) {
            if let Input::Http { headers, body, .. } = &mut operation.input {
                self.mask_parts(headers, body, &mut secrets);
            }
            let outcome = &mut operation.outcome;
            self.mask_parts(&mut outcome.headers, &mut outcome.body, &mut secrets);
            for effect in &mut operation.effects {
                self.mask_effect(&mut effect.call, &mut effect.result, &mut secrets);
            }
        }
        let expected = &mut capture.expected;
        self.mask_parts(&mut expected.headers, &mut expected.body, &mut secrets);
        let scrub = secrets.into_scrub(self);
        for operation in operations_mut(&mut capture) {
            scrub.operation(operation);
        }
        scrub.outcome(&mut capture.expected);
        capture
    }

    fn mask_effect(&self, call: &mut Call, result: &mut Value, secrets: &mut Secrets) {
        match call {
            Call::Http { headers, body, .. } => {
                self.mask_parts(headers, body, secrets);
                self.mask_http_result(result, secrets);
            }
            Call::Database { .. } | Call::Cache { .. } => self.mask_result_fields(result, secrets),
            Call::Env { name }
                if !PLAIN_ENV.contains(&name.as_str()) && !self.keep_env.contains(name) =>
            {
                self.mask_env_result(result, secrets);
            }
            _ => {}
        }
    }

    fn mask_env_result(&self, result: &mut Value, secrets: &mut Secrets) {
        if let Some(Value::String(text)) = result.get_mut("ok").and_then(|ok| ok.get_mut("value")) {
            secrets.add(text, true);
            if let Some(password) = url_password(text) {
                secrets.add(password, false);
            }
            *text = self.mask(text);
        }
    }

    fn mask_parts(&self, headers: &mut [(String, String)], body: &mut Body, secrets: &mut Secrets) {
        for (name, value) in headers.iter_mut() {
            self.mask_header(name, value, secrets);
        }
        self.mask_body(body, secrets);
    }

    fn mask_header(&self, name: &str, value: &mut String, secrets: &mut Secrets) {
        if is_secret_header(name) {
            for secret in header_secrets(name, value) {
                secrets.add(&secret, false);
                *value = value.replace(&secret, &self.mask(&secret));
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
        let list = result.get_mut("headers").and_then(Value::as_array_mut);
        let pairs = list.into_iter().flatten().filter_map(Value::as_array_mut);
        for pair in pairs {
            if let [Value::String(name), Value::String(value)] = pair.as_mut_slice() {
                self.mask_header(name, value, secrets);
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
            if let Ok(path) = JsonPath::try_from(format!("$..{name}")) {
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
        secrets.add(&text, false);
        *value = Value::String(self.mask(&text));
    }
}

/// The secret parts of a credential header: the token after the scheme in
/// `authorization`, and each cookie value in `cookie` and `set-cookie`.
fn header_secrets(name: &str, value: &str) -> Vec<String> {
    // `set-cookie` sets one cookie: the attributes after it hold no secret.
    let cookies = |n| value.split(';').take(n).filter_map(|p| p.split_once('='));
    let parts: Vec<&str> = match name.to_ascii_lowercase().as_str() {
        "cookie" => cookies(usize::MAX).map(|(_, v)| v.trim()).collect(),
        "set-cookie" => cookies(1).map(|(_, v)| v.trim()).collect(),
        "authorization" | "proxy-authorization" => {
            vec![value.split_once(' ').map_or(value, |(_, t)| t.trim())]
        }
        _ => vec![value],
    };
    let kept = |part: &&str| !part.is_empty() && !is_masked(part);
    parts.into_iter().filter(kept).map(str::to_owned).collect()
}

fn url_password(text: &str) -> Option<&str> {
    let authority = text.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    Some(userinfo.split_once(':')?.1)
}

fn looks_like_email(text: &str) -> bool {
    text.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && domain.contains('.') && !domain.contains(char::is_whitespace)
    })
}

fn operations_mut(capture: &mut Capture) -> impl Iterator<Item = &mut Operation> {
    let head = once(&mut capture.startup).chain(&mut capture.prefix);
    head.chain(once(&mut capture.target).chain(&mut capture.children))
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
    /// Adds a secret that is not a mask yet, to `env` when `env_only`.
    fn add(&mut self, text: &str, env_only: bool) {
        if !text.is_empty() && !is_masked(text) {
            let set = if env_only {
                &mut self.env
            } else {
                &mut self.everywhere
            };
            set.insert(text.to_owned());
        }
    }

    fn into_scrub(self, redactor: &Redactor) -> Scrub {
        let all: BTreeSet<&String> = self.everywhere.iter().chain(&self.env).collect();
        let pairs = |mut set: Vec<&String>| {
            set.retain(|secret| secret.chars().count() >= MIN_SCRUB_CHARS);
            let pairs = set.into_iter().map(|s| (s.clone(), redactor.mask(s)));
            let mut pairs: Vec<(String, String)> = pairs.collect();
            // Longer secrets first, so a secret that contains another one is
            // replaced whole.
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            pairs
        };
        let digest_mask = |secret: &&String| (digest(secret.as_bytes()), redactor.mask(secret));
        Scrub {
            everywhere: pairs(self.everywhere.iter().collect()),
            in_effects: pairs(all.iter().copied().collect()),
            digests: all.iter().map(digest_mask).collect(),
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
        self.input(&mut operation.input);
        self.outcome(&mut operation.outcome);
        for effect in &mut operation.effects {
            self.effect(&mut effect.call, &mut effect.result);
            effect.call_key = effect.call.key();
        }
    }

    fn input(&self, input: &mut Input) {
        let pairs = &self.everywhere;
        match input {
            Input::Http {
                path,
                headers,
                body,
                ..
            } => {
                *path = replace_all(path, pairs);
                scrub_parts(headers, body, pairs);
            }
            Input::Job { message } => scrub_value(message, pairs),
            _ => {}
        }
    }

    fn outcome(&self, outcome: &mut Outcome) {
        scrub_parts(&mut outcome.headers, &mut outcome.body, &self.everywhere);
        outcome.body_digest = outcome.body.digest();
        // A message can hold a stack trace with home paths, and a kept check
        // is committed. The message is not part of the error identity.
        if let Some(error) = &mut outcome.error {
            // A container's home is often `/`, which must stay as it is.
            let home = ["HOME", "USERPROFILE"]
                .iter()
                .find_map(|k| std::env::var(k).ok());
            let home = home.filter(|h| h.len() > 1).map(|h| (h, "~".to_owned()));
            // The SDK cuts a message at 1,000 characters, which can cut a
            // secret or the home path in two: the start left at the end goes.
            for (value, with) in self.everywhere.iter().chain(&home) {
                let mut text = error.message.replace(value, with);
                let cut = |n: &usize| value.is_char_boundary(*n) && text.ends_with(&value[..*n]);
                if let Some(n) = (2..value.len()).rev().find(cut) {
                    text.replace_range(text.len() - n.., with);
                }
                error.message = text;
            }
        }
    }

    fn effect(&self, call: &mut Call, result: &mut Value) {
        let pairs = &self.in_effects;
        if !matches!(call.kind(), EffectKind::Random | EffectKind::Clock) {
            scrub_value(result, pairs);
        }
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                *url = replace_all(url, pairs);
                scrub_parts(headers, body, pairs);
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
    pairs.iter().fold(text.to_owned(), |out, (secret, mask)| {
        out.replace(secret, mask)
    })
}

fn scrub_parts(headers: &mut [(String, String)], body: &mut Body, pairs: &[(String, String)]) {
    for (_, value) in headers.iter_mut() {
        *value = replace_all(value, pairs);
    }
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
impl Redactor {
    pub fn with_test_key(key: [u8; 32], fields: Vec<JsonPath>) -> Redactor {
        Redactor {
            key,
            ..Redactor::new(fields, Vec::new())
        }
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
        Redactor::with_test_key([7; 32], fields)
    }

    /// Regression (step 12 trial): a logged Prisma error put home paths and
    /// could put a secret into the message of a kept check.
    #[test]
    fn error_messages_lose_home_paths_and_secrets() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let token = "tok-1234567890";
        let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
        capture.target.input = Input::Http {
            method: "GET".into(),
            path: "/x".into(),
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            body: Body::Empty,
        };
        let message = format!("failed {token} at {home}/app/node_modules/x.js");
        capture.expected.error = Some(reproit_record::ErrorIdentity {
            error_type: "error_log".into(),
            frame: "server.js:1".into(),
            route: "GET /x".into(),
            message,
        });
        let error = redactor().redact(capture).expected.error.unwrap();
        assert!(
            !error.message.contains(&home) && !error.message.contains(token),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("at ~/app/node_modules/x.js"),
            "{}",
            error.message
        );
    }

    /// Regression (step 12 trial 3): the SDK cut a message inside a
    /// `file://` URL of the home path, and the start of the path stayed.
    #[test]
    fn a_message_cut_inside_a_home_path_or_secret_loses_the_start() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let token = "tok-1234567890";
        let cut_home = &home[..home.len().min(4)];
        for (tail, kept) in [
            (format!("at file://{cut_home}"), "at file://~"),
            ("x tok-12".to_owned(), "x "),
        ] {
            let mut capture =
                capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
            capture.target.input = Input::Http {
                method: "GET".into(),
                path: "/x".into(),
                headers: vec![("authorization".into(), format!("Bearer {token}"))],
                body: Body::Empty,
            };
            capture.expected.error = Some(reproit_record::ErrorIdentity {
                error_type: "error_log".into(),
                frame: "server.js:1".into(),
                route: "GET /x".into(),
                message: tail,
            });
            let message = redactor().redact(capture).expected.error.unwrap().message;
            assert!(
                message.starts_with(kept) && !message.contains("tok-1"),
                "{message}"
            );
            assert!(
                !message.contains(cut_home) || cut_home.len() < 2,
                "{message}"
            );
        }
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
            url_password("postgres://todo:pw-123@db:5432/x"),
            Some("pw-123")
        );
        assert_eq!(url_password("http://host/path"), None);
    }
}
