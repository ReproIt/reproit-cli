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
//! - the values of the credential headers (`SECRET_HEADERS`, `[redact]
//!   headers`) and of each header, JSON key, and query parameter with a
//!   secret name (`is_secret_name`),
//! - the `[redact] fields` JSON paths in bodies, and the same field names in
//!   dependency results and query parameters,
//! - environment values, the passwords in connection URLs, and signed tokens.
//!
//! The journal is redacted one record at a time (`journal.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

use hmac::{Hmac, KeyInit, Mac};
use reproit_record::config::{JsonPath, Redact};
use reproit_record::effect::{is_secret_header, is_secret_name};
use reproit_record::encode::to_canonical;
use reproit_record::limits::REDACT_KEY_MIN_BYTES;
use reproit_record::{Body, Call, Capture, EffectKind, Input, Operation, Outcome, digest};
use serde_json::Value;
use sha2::Sha256;

use self::journal::Journaled;

mod hash;
mod journal;
pub mod json_text;
pub mod mask_match;
mod outcome;
pub mod pii;
mod shape;
pub(crate) mod sql;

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
    if hash::is_mask(text) {
        return true;
    }
    mask_hex(text).is_some()
}

/// The hex digest inside a mask. A password hash mask has none.
pub fn mask_hex(text: &str) -> Option<&str> {
    let body = match text.split_once("://") {
        Some((scheme, rest)) if !scheme.is_empty() => rest.strip_suffix(".invalid").unwrap_or(""),
        _ => text.strip_suffix(MASK_DOMAIN).unwrap_or(text),
    };
    body.strip_prefix(MASK_PREFIX)
        .filter(|hex| hex.len() == MASK_HEX_CHARS && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `REPROIT_REDACT_KEY`, the secret of the deployment that makes masks
/// stable across processes, as the HMAC key (its SHA-256). It never comes
/// from configuration, so a mask cannot be made again from the repository.
pub fn deployment_key() -> Result<Option<[u8; 32]>, String> {
    let Some(key) = std::env::var_os("REPROIT_REDACT_KEY") else {
        return Ok(None);
    };
    checked_key(&key.into_encoded_bytes())
}

pub fn checked_key(key: &[u8]) -> Result<Option<[u8; 32]>, String> {
    if key.len() < REDACT_KEY_MIN_BYTES {
        let has = key.len();
        return Err(format!(
            "REPROIT_REDACT_KEY has {has} bytes, below {REDACT_KEY_MIN_BYTES}"
        ));
    }
    Ok(Some(<Sha256 as sha2::Digest>::digest(key).into()))
}

/// The warning for record mode when there is no valid deployment key.
pub fn key_warning() -> Option<String> {
    let problem = match deployment_key() {
        Ok(Some(_)) => return None,
        Ok(None) => "REPROIT_REDACT_KEY is not set".to_owned(),
        Err(error) => error,
    };
    Some(format!(
        "reproit: {problem}. Masks use a random key per process, so captures get no \
         subject index for `reproit remove --subject`. Set it to a random secret of \
         {REDACT_KEY_MIN_BYTES} or more bytes, for example from `openssl rand -hex 32`"
    ))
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
    /// Set for a deployment key: an ID that names the key, not the key.
    key_id: Option<String>,
    rules: Redact,
    /// `$..name` for the last name of each field rule, parsed once: every
    /// result that redaction parses is searched with them.
    any_depth: Vec<JsonPath>,
    journaled: RwLock<Journaled>,
}

impl Redactor {
    /// A redactor with the deployment key, else (with `key_warning`) a new
    /// random key, whose masks are stable only within the process.
    pub fn new(rules: Redact) -> Redactor {
        Redactor::with_key(rules, deployment_key().ok().flatten())
    }

    pub fn with_key(rules: Redact, deployment: Option<[u8; 32]>) -> Redactor {
        let mut key = [0_u8; 32];
        // Without OS randomness a fixed key still masks every value. Masks are
        // then guessable by brute force: weaker, but never unsafe for the app.
        let _ = getrandom::fill(&mut key);
        let key = deployment.unwrap_or(key);
        let journaled = RwLock::new(Journaled::new(&rules));
        let any_depth = (rules.fields.iter().filter_map(JsonPath::last_field))
            .filter_map(|name| JsonPath::try_from(format!("$..{name}")).ok())
            .collect();
        let mut redactor = Redactor {
            key,
            key_id: None,
            rules,
            any_depth,
            journaled,
        };
        let id = deployment.map(|_| redactor.mask("reproit key id"));
        redactor.key_id = id
            .as_deref()
            .and_then(mask_hex)
            .map(|hex| hex[..16].to_owned());
        redactor
    }

    pub fn key_id(&self) -> Option<&str> {
        self.key_id.as_deref()
    }

    /// The input digest of a crypto call over JSON (JWT claims), taken after
    /// redaction, so record (real values) and replay (masks) agree. A value
    /// under a rule name becomes `redacted`, not a mask: masks differ between
    /// processes, and the app can put a constant there. A known secret
    /// becomes its mask, which the replayed app holds instead.
    pub fn crypto_json_digest(&self, json: &str) -> String {
        let Ok(mut value) = serde_json::from_str::<Value>(json) else {
            return crypto_digest(json.as_bytes());
        };
        let mut hide = |found: &mut Value| {
            if !found.is_null() {
                *found = Value::String("redacted".into());
            }
        };
        for path in &self.any_depth {
            path.visit_mut(&mut value, &mut hide);
        }
        secret_strings(&mut value, false, &mut hide);
        if let Ok(journaled) = self.journaled.read() {
            journaled.mask_known(&mut value);
        }
        self.mask_pii(&mut value);
        digest(to_canonical(&value).unwrap_or_default().as_bytes())
    }

    /// The mask of `secret`. It keeps the shape of emails, URLs, and password
    /// hashes. An email is trimmed and lowercased first, and a phone number
    /// or SSN gets one form (`pii::normal_form`), so `remove --subject`
    /// finds it in any case or format.
    pub fn mask(&self, secret: &str) -> String {
        if is_masked(secret) {
            return secret.to_owned();
        }
        let scheme_char = |c: char| c.is_ascii_alphanumeric() || c == '+';
        let scheme = secret.split_once("://").map(|(scheme, _)| scheme);
        let scheme = scheme.filter(|s| !s.is_empty() && s.chars().all(scheme_char));
        let email = scheme.is_none()
            && secret
                .trim()
                .split_once('@')
                .is_some_and(|(local, domain)| {
                    !local.is_empty()
                        && domain.contains('.')
                        && !domain.contains(char::is_whitespace)
                });
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.key)
            .expect("HMAC accepts any key length");
        let text = if email {
            secret.trim().to_lowercase()
        } else {
            pii::normal_form(secret).unwrap_or_else(|| secret.to_owned())
        };
        mac.update(text.as_bytes());
        let mac = mac.finalize().into_bytes();
        if let Some(masked) = hash::mask(secret, &mac) {
            return masked;
        }
        let hex = hex::encode(mac);
        let name = format!("{MASK_PREFIX}{}", &hex[..MASK_HEX_CHARS]);
        match scheme {
            Some(scheme) => format!("{scheme}://{name}.invalid"),
            None if email => format!("{name}{MASK_DOMAIN}"),
            None => name,
        }
    }

    /// Returns the capture with every secret masked.
    pub fn redact(&self, mut capture: Capture) -> Capture {
        // First the rule-based masks, which also collect every secret value.
        let mut secrets = Secrets {
            random: random_forms(&capture),
            ..Secrets::default()
        };
        for operation in capture.operations_mut() {
            self.mask_input(&mut operation.input, &mut secrets);
            let outcome = &mut operation.outcome;
            self.mask_parts(&mut outcome.headers, &mut outcome.body, &mut secrets);
            for effect in &mut operation.effects {
                self.mask_effect(&mut effect.call, &mut effect.result, &mut secrets);
            }
        }
        let expected = &mut capture.expected;
        self.mask_parts(&mut expected.headers, &mut expected.body, &mut secrets);
        // Then personal data that no rule names, in the text the rules left.
        self.pii_capture(&capture, &mut secrets);
        // A crash or wanted capture comes from the journal of a process whose
        // key is not known here.
        let journaled = capture.crash.is_some() || capture.wanted;
        capture.mask_key = self.key_id.clone().filter(|_| !journaled);
        if self.key_id.is_some() {
            capture.subjects = std::mem::take(&mut secrets.subjects).into_iter().collect();
        }
        let scrub = secrets.into_scrub(self);
        for operation in capture.operations_mut() {
            scrub.operation(operation);
        }
        scrub.outcome(&mut capture.expected);
        capture
    }

    fn mask_input(&self, input: &mut Input, secrets: &mut Secrets) {
        match input {
            Input::Http {
                path,
                headers,
                body,
                ..
            } => {
                self.mask_url(path, secrets);
                self.mask_parts(headers, body, secrets);
            }
            Input::Job { message } => self.mask_json(message, secrets),
            _ => {}
        }
    }

    fn mask_effect(&self, call: &mut Call, result: &mut Value, secrets: &mut Secrets) {
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                self.mask_url(url, secrets);
                self.mask_parts(headers, body, secrets);
                self.mask_http_result(result, secrets);
            }
            Call::Env { name }
                if !PLAIN_ENV.contains(&name.as_str()) && !self.rules.keep_env.contains(name) =>
            {
                self.mask_env_result(result, secrets);
            }
            Call::Clock { .. } | Call::Random { .. } | Call::Env { .. } => {}
            call => {
                // A signed token is a credential, and a password hash can be cracked.
                let secret = |op: &str| op.ends_with("_sign") || op.ends_with("_hash");
                let signed = matches!(call, Call::Crypto { op, .. } if secret(op));
                match call {
                    Call::Database { sql, params } => {
                        self.mask_params(sql, params, secrets);
                        for param in params.iter_mut() {
                            self.mask_json_texts(param, secrets);
                        }
                    }
                    Call::Cache { args, .. } => {
                        for arg in args.iter_mut() {
                            self.mask_json_texts(arg, secrets);
                        }
                    }
                    _ => {}
                }
                if let Some(output) = result.pointer_mut("/ok/output").filter(|_| signed) {
                    self.mask_value(output, secrets);
                }
                without_schema(call, result, |rows| {
                    // A field rule names app data, not the fields of a driver
                    // error: `$.name` masked each Postgres error name `error`
                    // (trial 14). The scrub still masks rule values in it.
                    let app = rows.get("error").is_none();
                    for path in self.any_depth.iter().filter(|_| app) {
                        path.visit_mut(rows, &mut |f| self.mask_subject(f, secrets));
                    }
                    secret_strings(rows, false, &mut |found| self.mask_value(found, secrets));
                    self.mask_json_texts(rows, secrets);
                });
            }
        }
    }

    /// Masks each positional parameter whose column in the SQL text has a
    /// field rule's name, or a secret name and a string value (decision 153).
    fn mask_params(&self, sql: &str, params: &mut [Value], secrets: &mut Secrets) {
        let fields = &self.rules.fields;
        let field = |name: &str| {
            let same = |rule: &str| rule.eq_ignore_ascii_case(name);
            fields.iter().any(|f| f.last_field().is_some_and(same))
        };
        for (index, column) in sql::param_names(sql) {
            if let Some(param) = params.get_mut(index)
                && (field(column) || (is_secret_name(column) && param.is_string()))
            {
                self.mask_value(param, secrets);
            }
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
        let extra = self
            .rules
            .headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case(name));
        if is_secret_header(name) || extra {
            for secret in header_secrets(name, value) {
                secrets.add(&secret, false);
                *value = value.replace(&secret, &self.mask(&secret));
            }
        }
    }

    fn mask_body(&self, body: &mut Body, secrets: &mut Secrets) {
        match body {
            Body::Json { value } => self.mask_json(value, secrets),
            // Text that is not JSON and has no space is a form body, which
            // has the shape of a query.
            Body::Text { text } => {
                let json = self.mask_json_text(text, secrets);
                if !json && !text.contains(char::is_whitespace) {
                    *text = self.mask_pairs(text, secrets);
                }
            }
            _ => {}
        }
    }

    fn mask_json(&self, value: &mut Value, secrets: &mut Secrets) {
        for path in &self.rules.fields {
            path.visit_mut(value, &mut |found| self.mask_subject(found, secrets));
        }
        secret_strings(value, false, &mut |found| self.mask_value(found, secrets));
        self.mask_json_texts(value, secrets);
    }

    fn mask_url(&self, url: &mut String, secrets: &mut Secrets) {
        if let Some((base, query)) = url.split_once('?') {
            *url = format!("{base}?{}", self.mask_pairs(query, secrets));
        }
    }

    /// Masks each `name=value` pair whose name is secret or a field rule's
    /// name. The mask is of the decoded value, so it matches the value
    /// where the app passes it on.
    fn mask_pairs(&self, pairs: &str, secrets: &mut Secrets) -> String {
        let fields = &self.rules.fields;
        let field = |name: &str| fields.iter().any(|f| f.last_field() == Some(name));
        let masked = pairs.split('&').map(|pair| match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() && (is_secret_name(name) || field(name)) => {
                let decoded = pii::url_text(value);
                secrets.add(value, false);
                secrets.add(&decoded, false);
                let masked = self.mask(&decoded);
                if field(name) {
                    secrets
                        .subjects
                        .extend(mask_hex(&masked).map(str::to_owned));
                }
                format!("{name}={masked}")
            }
            _ => pair.to_owned(),
        });
        masked.collect::<Vec<_>>().join("&")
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

    /// Masks a value that a `[redact] fields` rule hides: an identity, such
    /// as an email. Secret names (tokens) are not identities.
    fn mask_subject(&self, value: &mut Value, secrets: &mut Secrets) {
        self.mask_value(value, secrets);
        let hex = value
            .as_str()
            .and_then(mask_hex)
            .filter(|h| !h.contains(char::is_uppercase));
        secrets.subjects.extend(hex.map(str::to_owned));
    }

    fn mask_value(&self, value: &mut Value, secrets: &mut Secrets) {
        let text = match &*value {
            Value::String(text) if secrets.random.contains(text) => return,
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Null => return,
            other => other.to_string(),
        };
        secrets.add(&text, false);
        *value = Value::String(self.mask(&text));
    }
}

/// Runs `f` on a result with the column metadata of a database result
/// (`fields`, `origins`) taken out. Table and column names are schema, not
/// data. A rule for `$.name` must not mask the column called `name`, or the
/// scrub replaces that word in every cached JSON key (trial 10). An
/// environment value such as a bucket name can equal a table name, and
/// seeded replay needs the real names.
fn without_schema(call: &Call, result: &mut Value, f: impl FnOnce(&mut Value)) {
    let database = matches!(call.kind(), EffectKind::Database);
    let schema = ["origins", "fields"].map(|key| {
        if !database {
            return None;
        }
        let ok = result.get_mut("ok").and_then(Value::as_object_mut);
        ok.and_then(|ok| ok.remove(key)).map(|value| (key, value))
    });
    f(result);
    if let Some(ok) = result.get_mut("ok").and_then(Value::as_object_mut) {
        ok.extend(schema.into_iter().flatten().map(|(k, v)| (k.to_owned(), v)));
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

/// Calls `visit` with each string under a secret name, at any depth.
/// Numbers and booleans stay: they hold no credential (`max_tokens`), and an
/// app computes with them.
fn secret_strings(value: &mut Value, inside: bool, visit: &mut dyn FnMut(&mut Value)) {
    match value {
        Value::Object(map) => map.iter_mut().for_each(|(key, child)| {
            secret_strings(child, inside || is_secret_name(key), visit);
        }),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| secret_strings(item, inside, visit)),
        Value::String(_) if inside => visit(value),
        _ => {}
    }
}

/// The hex form of each random result of `capture`, and the version 4 UUID
/// form of each 16-byte one, as both SDKs make it.
pub fn random_forms(capture: &Capture) -> BTreeSet<String> {
    let mut forms = BTreeSet::new();
    let effects = capture
        .operations()
        .flat_map(|operation| &operation.effects);
    for effect in effects.filter(|e| matches!(e.call, Call::Random { .. })) {
        let Some(text) = effect.result.get("ok").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(mut bytes) = hex::decode(text)
            && bytes.len() == 16
        {
            (bytes[6], bytes[8]) = (bytes[6] & 0x0f | 0x40, bytes[8] & 0x3f | 0x80);
            let mut uuid = hex::encode(bytes);
            for at in [20, 16, 12, 8] {
                uuid.insert(at, '-');
            }
            forms.insert(uuid);
        }
        forms.insert(text.to_owned());
    }
    forms
}

fn url_password(text: &str) -> Option<&str> {
    let authority = text.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    Some(userinfo.split_once(':')?.1)
}

#[derive(Default)]
struct Secrets {
    /// Replaced everywhere in the capture.
    everywhere: BTreeSet<String>,
    /// Environment values. They are replaced only inside dependency calls
    /// and results, because a short value such as a bucket name can also be a
    /// word in a request path.
    env: BTreeSet<String>,
    /// The mask hex of each value a field rule hid: the subject index.
    subjects: BTreeSet<String>,
    /// The hex and UUID forms of the capture's random results. Replay needs
    /// them raw, and `keep` gives them fresh values, so a secret equal to one
    /// (a session ID) stays raw too, or replay sees the raw value where the
    /// capture has its mask.
    random: BTreeSet<String>,
    /// The personal data that the detector found, also in `everywhere`.
    /// Only these are replaced in SQL text.
    pii: BTreeSet<String>,
    /// The URL-encoded form of a value (`carol%40corp.io`), and the mask in
    /// the same form.
    aliases: BTreeMap<String, String>,
}

impl Secrets {
    /// Adds a secret that is not a mask yet, to `env` when `env_only`.
    fn add(&mut self, text: &str, env_only: bool) {
        if !text.is_empty() && !is_masked(text) && !self.random.contains(text) {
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
            // An alias has its own mask, also when a rule added its text.
            let kept = |s: &&String| !self.aliases.contains_key(*s);
            set.retain(|s| s.chars().count() >= MIN_SCRUB_CHARS && kept(s));
            let pairs = set.into_iter().map(|s| (s.clone(), redactor.mask(s)));
            let aliases = self
                .aliases
                .iter()
                .map(|(raw, mask)| (raw.clone(), mask.clone()));
            let mut pairs: Vec<(String, String)> = pairs.chain(aliases).collect();
            // Longer secrets first, so a secret that contains another one is
            // replaced whole.
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            pairs
        };
        let digest_mask = |secret: &&String| (digest(secret.as_bytes()), redactor.mask(secret));
        Scrub {
            everywhere: pairs(self.everywhere.iter().collect()),
            in_effects: pairs(all.iter().copied().collect()),
            in_sql: pairs(self.pii.iter().collect()),
            digests: all.iter().map(digest_mask).collect(),
        }
    }
}

struct Scrub {
    everywhere: Vec<(String, String)>,
    in_effects: Vec<(String, String)>,
    /// Personal data in SQL text. Other secrets stay there, because an
    /// environment value can also be a table name.
    in_sql: Vec<(String, String)>,
    /// Plain digests of secrets, as the SDK puts them in crypto calls, mapped
    /// to masks.
    digests: std::collections::BTreeMap<String, String>,
}

impl Scrub {
    fn operation(&self, operation: &mut Operation) {
        operation.name = replace_all(&operation.name, &self.everywhere);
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
            without_schema(call, result, |rows| scrub_value(rows, pairs));
        }
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                *url = replace_all(url, pairs);
                scrub_parts(headers, body, pairs);
            }
            Call::Database { sql, params } => {
                *sql = replace_all(sql, &self.in_sql);
                for param in params {
                    scrub_value(param, pairs);
                }
            }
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

/// Replaces each `(old, new)` text pair in every string of `value`, and a
/// card number that is a JSON number with the mask of its digits (a string).
pub fn scrub_value(value: &mut Value, pairs: &[(String, String)]) {
    match value {
        Value::String(text) => *text = replace_all(text, pairs),
        Value::Array(items) => items.iter_mut().for_each(|item| scrub_value(item, pairs)),
        Value::Object(map) => map.values_mut().for_each(|item| scrub_value(item, pairs)),
        Value::Number(number) => {
            let text = pii::card_number(number);
            let pair = text.and_then(|text| pairs.iter().find(|(secret, _)| *secret == text));
            if let Some((_, mask)) = pair {
                *value = Value::String(mask.clone());
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
}

#[cfg(test)]
impl Redactor {
    pub fn with_test_key(key: [u8; 32], fields: Vec<JsonPath>) -> Redactor {
        Redactor {
            key,
            key_id: None,
            ..Redactor::new(Redact {
                fields,
                ..Redact::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::config::Redact;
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
            function: String::new(),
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
                function: String::new(),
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

    fn effect(seq: u32, call: Call, result: Value) -> Effect {
        Effect::new(seq, call, result)
    }

    /// Regression (step 13 adoption trial): `password_hash`, `reset_token`,
    /// `x-access-token`, `x-session-id`, and `?access_token=` were stored,
    /// and `[redact] fields` and headers had no effect on them.
    #[test]
    fn secret_names_are_masked_wherever_they_appear() {
        let rules = Redact {
            fields: vec![JsonPath::try_from("$.email".to_owned()).unwrap()],
            headers: vec!["X-Tenant-Key".into()],
            ..Redact::default()
        };
        let redactor = Redactor::new(rules);
        let path = "/me?access_token=qs_SECRET_token_abc123&page=2&email=bob%40corp.io";
        let mut input = http_input(
            "POST",
            path,
            json!({"user": {"accessToken": "body-tok-1234"},
            "token_count": 5}),
        );
        if let Input::Http { headers, .. } = &mut input {
            headers.push(("x-access-token".into(), "hdr_SECRET_xaccess_999".into()));
            headers.push(("X-Session-Id".into(), "sess_SECRET_777".into()));
            headers.push(("x-tenant-key".into(), "tenant-key-3333".into()));
        }
        let row = json!({"id": 1, "password_hash": "$2b$10$hashhashhash", "email": "bob@corp.io",
            "reset_token": "rst_live_abcdef"});
        let http = Call::Http {
            method: "POST".into(),
            url: "https://pay.test/charge?api_key=out-key-4321&mode=live".into(),
            headers: vec![("X-Api-Token".into(), "out-hdr-8765".into())],
            body: Body::Json {
                value: json!({"card": {"cvc": "321"}}),
            },
        };
        let effects = vec![
            effect(
                0,
                Call::Database {
                    sql: "SELECT * FROM users".into(),
                    params: vec![],
                },
                json!({"ok": {"rows": [row]}}),
            ),
            effect(
                1,
                Call::Cache {
                    command: "HGETALL".into(),
                    args: vec![json!("s")],
                },
                json!({"ok": {"Session": "cache-sess-5678"}}),
            ),
            effect(
                2,
                http,
                json!({"ok": {"status": 200,
                "headers": [["x-session-id", "resp-sess-1111"]],
                "body": {"encoding": "json", "value": {"client_secret": "up-secret-2222"}}}}),
            ),
        ];
        let mut capture = capture_with(
            input,
            effects,
            json!({"token_type": "Bearer",
            "reset_token": "rst_live_abcdef"}),
        );
        capture.target.outcome.headers =
            vec![("x-access-token".into(), "hdr_SECRET_xaccess_999".into())];
        // `reproit list` shows the name, which can be the request line.
        capture.target.name = format!("GET {path}");
        let redacted = redactor.redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        for secret in [
            "qs_SECRET_token_abc123",
            "hdr_SECRET_xaccess_999",
            "sess_SECRET_777",
            "tenant-key-3333",
            "body-tok-1234",
            "hashhashhash",
            "rst_live_abcdef",
            "bob%40corp.io",
            "bob@corp.io",
            "cache-sess-5678",
            "out-key-4321",
            "out-hdr-8765",
            "\"321\"",
            "resp-sess-1111",
            "up-secret-2222",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        for kept in [
            "\"token_type\":\"Bearer\"",
            "\"token_count\":5",
            "page=2",
            "mode=live",
        ] {
            assert!(text.contains(kept), "{kept} changed: {text}");
        }
        let Input::Http { path, .. } = &redacted.target.input else {
            panic!("http input expected");
        };
        let email = redactor.mask("bob@corp.io");
        assert!(path.ends_with(&format!("&email={email}")), "{path}");
        // The same email in the row gets the same mask, so replay matches.
        assert_eq!(
            redacted.target.effects[0].result["ok"]["rows"][0]["email"],
            json!(email)
        );
    }

    /// Regression (step 13 adoption trial): the email in `jwt.verify` claims
    /// stayed raw when the token was issued before the process started.
    #[test]
    fn field_rules_apply_to_crypto_results() {
        let crypto = Call::Crypto {
            op: "jwt_verify".into(),
            input_digest: digest(b"t"),
            key_digest: digest(b"k"),
        };
        let claims = json!({"ok": {"claims": {"sub": "24", "email": "user24@corp.io"}}});
        let input = http_input("GET", "/x", Value::Null);
        let capture = capture_with(input, vec![effect(0, crypto, claims)], json!({"sub": "24"}));
        let redacted = redactor().redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        assert!(!text.contains("user24@corp.io"), "{text}");
        assert!(text.contains("\"sub\":\"24\""), "{text}");
    }

    /// Regression (step 13 adoption trial): a `jwt.sign` output, a live
    /// credential, was stored when no rule named the field that held it.
    #[test]
    fn a_signed_token_is_masked_everywhere() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI3In0.c2lnbmF0dXJl";
        let sign = Call::Crypto {
            op: "jwt_sign".into(),
            input_digest: digest(b"claims"),
            key_digest: digest(b"k"),
        };
        let input = http_input("POST", "/login", Value::Null);
        let effects = vec![effect(0, sign, json!({"ok": {"output": token}}))];
        let mut capture = capture_with(input, effects, json!({"jwt": token}));
        capture.target.outcome.headers =
            vec![("set-cookie".into(), format!("auth={token}; Path=/"))];
        let redactor = Redactor::new(Redact::default());
        let redacted = redactor.redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        assert!(!text.contains(token), "{text}");
        // The app gets the recorded mask in replay and returns it.
        let mask = json!(redactor.mask(token));
        assert_eq!(redacted.target.effects[0].result["ok"]["output"], mask);
        let Body::Json { value } = &redacted.target.outcome.body else {
            panic!("json body expected");
        };
        assert_eq!(value["jwt"], mask);
    }

    /// Regression (step 13 adoption trial): the JWT claims held the real
    /// email in record and its mask in replay, so replay of unchanged code
    /// diverged at `jwt_sign`.
    #[test]
    fn a_crypto_json_digest_is_the_same_in_record_and_replay() {
        let fields = vec![JsonPath::try_from("$.email".to_owned()).unwrap()];
        let rules = Redact {
            fields,
            ..Redact::default()
        };
        let record = Redactor::new(rules.clone());
        let email = "alice@corp.io";
        let row = json!({"t": "effect", "id": "h1", "call": {"kind": "database",
            "call": {"sql": "SELECT 1", "params": []}},
            "result": {"ok": {"rows": [{"email": email}]}}});
        record.journal(row.to_string().as_bytes(), false).unwrap();
        let claims = |email: &str| {
            json!({"options": {"expiresIn": "1h"}, "payload": {"sub": 1, "email": email,
                "alias": email, "session_id": "constant-in-code"}})
            .to_string()
        };
        // Replay has no recorder: the rules alone, with another key.
        let replay = Redactor::new(rules);
        let masked = record.mask(email);
        assert_eq!(
            record.crypto_json_digest(&claims(email)),
            replay.crypto_json_digest(&claims(&masked))
        );
        assert_ne!(
            record.crypto_json_digest(&claims(email)),
            record.crypto_json_digest(&claims("bob@corp.io").replace("\"sub\":1", "\"sub\":2"))
        );
        // Claims with nothing to redact keep their digest, so older
        // captures still replay.
        let plain = r#"{"options":{"noTimestamp":true},"payload":{"role":"admin","sub":"16"}}"#;
        assert_eq!(record.crypto_json_digest(plain), digest(plain.as_bytes()));
        // A session ID is a credential and often random: its value does not
        // change the digest, so a kept check can get a fresh one.
        let session = |sid: &str| format!(r#"{{"payload":{{"sid":"{sid}","sub":"16"}}}}"#);
        assert_eq!(
            record.crypto_json_digest(&session("73d8a7c3-531d-4049-af96-cbf7e13c2770")),
            record.crypto_json_digest(&session("abababab-abab-4bab-abab-abababababab"))
        );
        assert_eq!(record.crypto_json_digest("not json"), digest(b"not json"));
    }

    #[test]
    fn url_password_is_a_secret() {
        assert_eq!(
            url_password("postgres://todo:pw-123@db:5432/x"),
            Some("pw-123")
        );
        assert_eq!(url_password("http://host/path"), None);
    }

    fn keyed(fields: &[&str]) -> Redactor {
        let fields = fields
            .iter()
            .map(|f| JsonPath::try_from((*f).to_owned()).unwrap());
        let rules = Redact {
            fields: fields.collect(),
            ..Redact::default()
        };
        Redactor::with_key(rules, checked_key(&[9; 32]).unwrap())
    }

    #[test]
    fn a_deployment_key_makes_masks_stable_and_is_checked() {
        let (one, two) = (keyed(&[]), keyed(&[]));
        assert_eq!(one.mask("Bob@Corp.io "), two.mask("bob@corp.io"));
        assert_eq!(one.key_id(), two.key_id());
        assert_eq!(one.key_id().unwrap().len(), 16);
        let process = Redactor::with_key(Redact::default(), None);
        assert_eq!(process.key_id(), None);
        assert_ne!(process.mask("bob@corp.io"), one.mask("bob@corp.io"));
        assert!(checked_key(&[1; REDACT_KEY_MIN_BYTES - 1]).is_err());
        assert!(checked_key(&[1; REDACT_KEY_MIN_BYTES]).unwrap().is_some());
        // Only emails are normalized: other values keep their case.
        assert_ne!(one.mask("ABC-123"), one.mask("abc-123"));
    }

    /// Regression (step 13 adoption trial 8): nothing mapped a person to the
    /// captures that hold them, also through another user's prefix.
    #[test]
    fn subjects_are_the_field_rule_masks_of_the_whole_capture() {
        let input = http_input(
            "POST",
            "/login?email=carol%40corp.io",
            json!({"email": "bob@corp.io"}),
        );
        let row = json!({"ok": {"rows": [{"email": "dan@corp.io", "session_id": "s-123456"}]}});
        let call = Call::Database {
            sql: "SELECT 1".into(),
            params: vec![],
        };
        let mut capture = capture_with(input, vec![Effect::new(0, call, row)], Value::Null);
        let mut earlier = capture.target.clone();
        earlier.id = "h0".to_owned().try_into().unwrap();
        earlier.input = http_input("POST", "/login", json!({"email": "alice@corp.io"}));
        earlier.effects = vec![];
        capture.prefix.push(earlier);
        let redactor = keyed(&["$.email"]);
        let redacted = redactor.redact(capture.clone());
        let hex = |value: &str| mask_hex(&redactor.mask(value)).unwrap().to_owned();
        let mut expected: Vec<String> = [
            "alice@corp.io",
            "bob@corp.io",
            "carol@corp.io",
            "dan@corp.io",
        ]
        .map(hex)
        .to_vec();
        expected.sort();
        assert_eq!(redacted.subjects, expected, "a secret name is no subject");
        assert_eq!(redacted.mask_key.as_deref(), redactor.key_id());
        encode_capture(&redacted).unwrap();
        // The journal holds masks: they are still subjects, but the key that
        // made them is not known.
        let mut journaled = redacted.clone();
        journaled.wanted = true;
        let again = redactor.redact(journaled);
        assert_eq!((again.subjects, again.mask_key), (expected, None));
        // A key per process gives no index.
        let process = Redactor::with_key(redactor.rules.clone(), None).redact(capture);
        assert_eq!((process.subjects, process.mask_key), (vec![], None));
    }

    /// Regression (step 13 acceptance): the bucket name `attachments` from the
    /// environment replaced the table name `attachments` in the column origins
    /// of a database result, so seeded replay found no such table.
    #[test]
    fn an_environment_value_leaves_table_names_in_database_results() {
        let env = Call::Env {
            name: "S3_BUCKET".into(),
        };
        let database = Call::Database {
            sql: "SELECT object_key FROM attachments".into(),
            params: vec![],
        };
        let origins =
            json!([{"column": "object_key", "name": "object_key", "table": "attachments"}]);
        let rows = json!([["attachments/1"]]);
        let effects = vec![
            effect(0, env, json!({"ok": {"value": "attachments"}})),
            effect(
                1,
                database,
                json!({"ok": {"origins": origins, "rows": rows}}),
            ),
        ];
        let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
        let redacted = Redactor::new(Redact::default()).redact(capture);
        let result = &redacted.target.effects[1].result["ok"];
        assert_eq!(result["origins"], origins);
        assert_ne!(
            result["rows"], rows,
            "an environment value in a row is still masked"
        );
    }

    /// Regression (trial 10): a `$.name` rule masked the column called
    /// `name` in the `fields` metadata of a `pg` result. The scrub then put
    /// that mask in place of every `"name"` key in a cached JSON value, so
    /// replay of the unchanged app diverged at the cache `SET`.
    #[test]
    fn a_field_rule_leaves_column_names_and_cached_json_keys() {
        let database = Call::Database {
            sql: "SELECT sku, name FROM products".into(),
            params: vec![],
        };
        let fields = json!([{"dataTypeID": 25, "name": "sku"}, {"dataTypeID": 25, "name": "name"}]);
        let rows = json!([{"sku": "MUG-01", "name": "Ann Example"}]);
        let cached = r#"{"sku":"MUG-01","name":"Ann Example"}"#;
        let set = Call::Cache {
            command: "SET".into(),
            args: vec![json!("product:MUG-01"), json!(cached)],
        };
        let effects = vec![
            effect(0, database, json!({"ok": {"fields": fields, "rows": rows}})),
            effect(1, set, json!({"ok": "OK"})),
        ];
        let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
        let rule = JsonPath::try_from("$.name".to_owned()).unwrap();
        let redacted = Redactor::with_test_key([7; 32], vec![rule]).redact(capture);
        let result = &redacted.target.effects[0].result["ok"];
        assert_eq!(result["fields"], fields);
        assert_ne!(result["rows"][0]["name"], json!("Ann Example"));
        let Call::Cache { args, .. } = &redacted.target.effects[1].call else {
            panic!("a cache call");
        };
        let arg = args[1].as_str().unwrap();
        assert!(arg.contains(r#""name":"#), "{arg}");
        assert!(!arg.contains("Ann Example"), "{arg}");
    }

    /// A failed `pg` query by `id = 'NaN'`, and a row with a name, under a
    /// `$.name` rule.
    fn postgres_error_capture() -> (Capture, Redactor) {
        let select = |sql: &str| Call::Database {
            sql: sql.into(),
            params: vec![],
        };
        let error = json!({"name": "error", "code": "22P02",
            "message": "invalid input syntax for type integer: \"NaN\""});
        let rows = json!({"ok": {"rows": [{"name": "Zendaya Example"}]}});
        let effects = vec![
            effect(0, select("SELECT name FROM users"), rows),
            effect(
                1,
                select("SELECT * FROM users WHERE id = 'NaN'"),
                json!({"error": error}),
            ),
        ];
        let input = http_input("GET", "/users/NaN", Value::Null);
        let mut capture = capture_with(input, effects, Value::Null);
        capture.label = reproit_record::Label::Failure;
        capture.target.outcome = Outcome::new(500, vec![], Body::Empty, Some(thrown("error")));
        capture.expected = capture.target.outcome.clone();
        let rule = JsonPath::try_from("$.name".to_owned()).unwrap();
        (capture, Redactor::with_test_key([7; 32], vec![rule]))
    }

    /// The error that the app throws from a failed query: the SDK gives it
    /// the recorded name.
    fn thrown(name: &str) -> reproit_record::ErrorIdentity {
        reproit_record::ErrorIdentity {
            error_type: name.into(),
            frame: "server.js:45".into(),
            route: "GET /users/:id".into(),
            function: "loadUser".into(),
            message: "invalid input syntax".into(),
        }
    }

    /// Regression (trial 14): a `$.name` rule masked the name `error` of
    /// each Postgres error. Replay threw the error with the mask as its name,
    /// so the unchanged app gave `different_failure`.
    #[test]
    fn a_postgres_error_with_a_name_rule_still_fails_in_replay() {
        let (capture, redactor) = postgres_error_capture();
        let redacted = redactor.redact(capture);
        let rows = &redacted.target.effects[0].result["ok"]["rows"];
        assert!(is_masked(rows[0]["name"].as_str().unwrap()), "{rows}");
        let error = &redacted.target.effects[1].result["error"];
        let outcome = Outcome::new(
            500,
            vec![],
            Body::Empty,
            Some(thrown(error["name"].as_str().unwrap())),
        );
        let end = crate::compare::ReplayEnd::Outcome {
            outcome,
            handled: true,
            peak_memory_bytes: None,
        };
        let verdict = crate::compare::compare(&redacted, &end, &[]).verdict;
        assert_eq!(verdict, reproit_record::Verdict::StillFails, "{error}");
    }

    /// Regression (trial 14): the masked error name `error` was a secret,
    /// so the scrub replaced the word in other text, in the capture and in
    /// each later journal record (`total_redacted-..._replies`).
    #[test]
    fn a_name_rule_leaves_the_word_error_in_other_text() {
        let (mut capture, redactor) = postgres_error_capture();
        let info = Call::Cache {
            command: "INFO".into(),
            args: vec![json!("stats")],
        };
        let reply = json!({"ok": "# Stats\r\ntotal_error_replies:0\r\n"});
        capture
            .target
            .effects
            .push(effect(2, info.clone(), reply.clone()));
        let redacted = redactor.redact(capture.clone());
        assert_eq!(redacted.target.effects[2].result, reply);
        for effect in &capture.target.effects {
            let mut record = json!({"t": "effect", "id": "h1", "result": effect.result});
            record["call"] = serde_json::to_value(&effect.call).unwrap();
            let json = record.to_string();
            let out = redactor.journal(json.as_bytes(), false).unwrap();
            if effect.call == info {
                assert_eq!(String::from_utf8_lossy(&out), json);
            }
        }
    }

    /// Regression (step 13 acceptance): the login's session UUID came from a
    /// raw random result, but its mask replaced it in the cache key, so strict
    /// replay of the unchanged app diverged at the cache `SET`.
    #[test]
    fn a_session_id_from_a_random_result_stays_raw() {
        let random = Call::Random {
            bytes: 16,
            api: Some("crypto.randomUUID".into()),
        };
        let uuid = "239c442a-fbb5-42c2-85d1-a273747a705f";
        let key = format!("session:{uuid}");
        let set = Call::Cache {
            command: "SET".into(),
            args: vec![json!(key), json!("474")],
        };
        let verify = Call::Crypto {
            op: "jwt_verify".into(),
            input_digest: "sha256:x".into(),
            key_digest: "sha256:y".into(),
        };
        let claims = json!({"ok": {"claims": {"sid": uuid, "sub": "474"}}});
        let effects = vec![
            effect(0, random, json!({"ok": "239c442afbb502c245d1a273747a705f"})),
            effect(1, set.clone(), json!({"ok": "OK"})),
            effect(2, verify.clone(), claims.clone()),
        ];
        let capture = capture_with(
            http_input("POST", "/login", Value::Null),
            effects,
            Value::Null,
        );
        let redacted = Redactor::new(Redact::default()).redact(capture);
        assert_eq!(redacted.target.effects[1].call, set);
        assert_eq!(redacted.target.effects[2].result, claims);
        // With no random result in the capture, the session ID is masked.
        let effects = vec![
            effect(0, set, json!({"ok": "OK"})),
            effect(1, verify, claims),
        ];
        let capture = capture_with(
            http_input("GET", "/todos", Value::Null),
            effects,
            Value::Null,
        );
        let text = String::from_utf8(
            encode_capture(&Redactor::new(Redact::default()).redact(capture)).unwrap(),
        )
        .unwrap();
        assert!(!text.contains(uuid), "{text}");
    }
}
