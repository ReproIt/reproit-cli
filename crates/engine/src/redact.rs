//! Redaction runs before a capture is written or sent. First the rules mask
//! values in place and collect each secret: credential headers, secret
//! names, `[redact] fields`, environment values, and signed tokens. Then the
//! detector collects personal data (`pii`), and the scrub replaces each
//! secret in the rest of the capture (`scrub`). The journal is redacted one
//! record at a time (`journal`). Effect results have the SDK wire shape
//! `{"ok": ...}` or `{"error": ...}`.

use std::collections::BTreeSet;
use std::sync::RwLock;

use hmac::{Hmac, KeyInit};
use reproit_record::config::{JsonPath, Redact};
use reproit_record::effect::{
    CardField, beside_person, card_field, is_bare_name, is_person_field, is_person_key,
    is_secret_header, is_secret_name,
};
use reproit_record::encode::to_canonical;
use reproit_record::{Body, Call, Capture, EffectKind, Input, Outcome, System, digest};
use serde_json::Value;
use sha2::Sha256;

use self::defaults::is_plain;
pub use self::defaults::stays_raw;
use self::journal::Journaled;
pub use self::mask::{
    REDACT_KEY, REDACT_KEY_FILE, checked_key, crypto_digest, deployment_key, is_masked, mask_hex,
    record_key, subject_form,
};
use self::scrub::Secrets;
pub use self::scrub::{replace_texts, scrub_value};

mod defaults;
mod journal;
pub mod json_text;
mod log;
mod mask;
pub mod mask_match;
pub mod pii;
mod scrub;
mod shape;
pub(crate) mod sql;

/// Name words of a secret environment variable besides `is_secret_name`
/// (`STRIPE_KEY`), and prefixes of known key and token formats.
const SECRET_ENV_WORDS: &[&str] = &["KEY", "PASS", "PWD", "SALT", "PEPPER", "DSN", "AUTH"];
const TOKEN_PREFIXES: &str = "AKIA ASIA ghp_ gho_ ghu_ ghs_ ghr_ github_pat_ glpat- xox sk_live_ \
    sk_test_ rk_live_ sk- SG. AIza eyJ";

pub struct Redactor {
    /// The HMAC state after the key, so a mask hashes only its value.
    mac: Hmac<Sha256>,
    /// Set for a deployment key: an ID that names the key, not the key.
    key_id: Option<String>,
    rules: Redact,
    fields: Paths,
    /// The `[redact] keep` paths (decision 244).
    keep: Paths,
    journaled: RwLock<Journaled>,
}

/// The paths of `[redact] fields` or `[redact] keep`. The last name of each
/// applies at any depth in a dependency result, a query, and JSON text, and
/// names an SQL column.
#[derive(Default)]
struct Paths {
    /// The paths from the root of a body or a job message.
    roots: Vec<JsonPath>,
    names: Vec<String>,
    /// `$..name` for each of `names`, parsed once.
    any_depth: Vec<JsonPath>,
}

impl Paths {
    fn new(paths: Vec<JsonPath>) -> Paths {
        let last = paths.iter().filter_map(JsonPath::last_field);
        let names: Vec<String> = last.map(str::to_owned).collect();
        let path = |name: &String| JsonPath::try_from(format!("$..{name}")).ok();
        let any_depth = names.iter().filter_map(path).collect();
        Paths {
            roots: paths,
            names,
            any_depth,
        }
    }

    /// True when `column` is one of the names.
    fn names(&self, column: &str) -> bool {
        let same = |name: &String| name.eq_ignore_ascii_case(column);
        self.names.iter().any(same)
    }
}

impl Redactor {
    /// A redactor with the deployment key, else a new random key, whose masks
    /// are stable only within the process. Record mode needs the deployment
    /// key (`Recorder::configured`), so only replay and the CLI get here.
    pub fn new(rules: Redact) -> Redactor {
        Redactor::with_key(rules, deployment_key().ok())
    }

    pub fn with_key(rules: Redact, deployment: Option<[u8; 32]>) -> Redactor {
        let mut key = [0_u8; 32];
        // Without OS randomness a fixed key still masks every value. Masks are
        // then guessable by brute force: weaker, but never unsafe for the app.
        let _ = getrandom::fill(&mut key);
        let key = deployment.unwrap_or(key);
        let mut redactor = Redactor {
            mac: <Hmac<Sha256> as KeyInit>::new_from_slice(&key).expect("HMAC takes any key"),
            key_id: None,
            journaled: RwLock::new(Journaled::new(&rules)),
            fields: Paths::new(rules.fields.clone()),
            keep: Paths::new(rules.keep.clone()),
            rules,
        };
        let id = deployment.map(|_| redactor.mask("reproit key id"));
        let hex = id.as_deref().and_then(mask_hex);
        redactor.key_id = hex.map(|hex| hex[..16].to_owned());
        redactor
    }

    pub fn key_id(&self) -> Option<&str> {
        self.key_id.as_deref()
    }

    /// `text` with each email, phone number, SSN, and card masked: the guard
    /// of the CLI output that shows capture values (decision 241).
    pub fn masked_text(&self, text: &str) -> String {
        let mut value = Value::String(text.to_owned());
        self.mask_pii(&mut value);
        value.as_str().unwrap_or_default().to_owned()
    }

    /// `masked_text` for each string in `value`. A number stays, because in
    /// output it is a time or a count, and record already masked cards.
    pub fn mask_output(&self, value: &mut Value) {
        each_leaf(value, &mut |leaf| {
            if leaf.is_string() {
                self.mask_pii(leaf);
            }
        });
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
        for path in &self.fields.any_depth {
            path.visit_mut(&mut value, &mut hide);
        }
        secret_strings(&mut value, None, false, &mut |_, found| hide(found));
        if let Ok(journaled) = self.journaled.read() {
            journaled.mask_known(&mut value);
        }
        self.mask_pii(&mut value);
        // Record holds a value where replay holds its default mask (decision
        // 244), so each string that is not plain counts as one word.
        each_leaf(&mut value, &mut |leaf| {
            if leaf.as_str().is_some_and(|text| !is_plain(text)) {
                hide(leaf);
            }
        });
        digest(to_canonical(&value).unwrap_or_default().as_bytes())
    }

    /// Returns the capture with every secret masked.
    pub fn redact(&self, mut capture: Capture) -> Capture {
        let random = random_forms(&capture);
        let mut secrets = Secrets {
            random: random.clone(),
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
        // Personal data that no rule names, in the text the rules left.
        self.pii_capture(&mut capture, &mut secrets);
        // A crash capture comes from the journal of a process whose key is
        // not known here.
        let journaled = capture.crash.is_some();
        capture.mask_key = self.key_id.clone().filter(|_| !journaled);
        if self.key_id.is_some() {
            capture.subjects = std::mem::take(&mut secrets.subjects).into_iter().collect();
        }
        let scrub = secrets.into_scrub(self);
        for operation in capture.operations_mut() {
            scrub.operation(operation);
        }
        scrub.outcome(&mut capture.expected);
        self.default_capture(&mut capture, &random);
        capture
    }

    /// A replayed outcome that `keep` stores as the expected one, masked as
    /// `redact` masks the expected outcome. The app makes some values itself
    /// (a time can pass the Luhn check, decision 179). `random` holds the
    /// capture's `random_forms`. Also returns the subject of each new mask.
    pub fn redact_outcome(
        &self,
        mut outcome: Outcome,
        random: &BTreeSet<String>,
    ) -> (Outcome, BTreeSet<String>) {
        let mut secrets = Secrets {
            random: random.clone(),
            ..Secrets::default()
        };
        self.mask_parts(&mut outcome.headers, &mut outcome.body, &mut secrets);
        self.pii_outcome(&mut outcome, &mut secrets);
        let subjects = std::mem::take(&mut secrets.subjects);
        secrets.into_scrub(self).outcome(&mut outcome);
        self.default_outcome(&mut outcome, random);
        (outcome, subjects)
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
            Input::Job { message } => self.mask_json(message, &self.rules.fields, false, secrets),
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
            Call::Env { name } if !self.rules.keep_env.contains(name) => {
                self.mask_env_result(name, result, secrets);
            }
            Call::Clock { .. } | Call::Random { .. } | Call::Env { .. } => {}
            call => {
                // A signed token is a credential, and a password hash can be cracked.
                let secret = |op: &str| op.ends_with("_sign") || op.ends_with("_hash");
                let signed = matches!(call, Call::Crypto { op, .. } if secret(op));
                let people = matches!(call, Call::Database { system, sql, .. }
                    if sql::on_person_table(*system, sql));
                match call {
                    Call::Database {
                        system: System::Mongodb,
                        params,
                        ..
                    } => params
                        .iter_mut()
                        .for_each(|p| self.mask_document(p, secrets)),
                    Call::Database {
                        system,
                        sql,
                        params,
                    } => self.mask_params(*system, sql, params, secrets),
                    _ => {}
                }
                for param in call.params_mut().into_iter().flatten() {
                    self.mask_json_texts(param, secrets);
                }
                if let Some(output) = result.pointer_mut("/ok/output").filter(|_| signed) {
                    self.mask_value(output, secrets);
                }
                without_schema(call, result, |rows| {
                    // A field rule or a table of people names app data, not the
                    // fields of a driver error: `$.name` masked each Postgres error
                    // name `error` (trial 14). The scrub still masks rule values.
                    let app = rows.get("error").is_none();
                    let all = self.fields.any_depth.as_slice();
                    let paths = if app { all } else { &[] };
                    self.mask_json(rows, paths, people && app, secrets);
                });
            }
        }
    }

    /// Masks each positional parameter whose column in the SQL text has a
    /// field rule's name, or a secret or person name that hides its value
    /// (decisions 153, 195, and 221). The parameters of one statement are one object for a
    /// card expiry (decision 197) and for a bare name, as is a table of
    /// people (decision 234). MySQL binds an object to one `?` as
    /// `key = value` pairs (`SET ?`), so its keys name columns too.
    fn mask_params(&self, system: System, sql: &str, params: &mut [Value], secrets: &mut Secrets) {
        let people = sql::on_person_table(system, sql);
        if system == System::Mysql {
            for object in params.iter_mut().filter(|param| param.is_object()) {
                self.mask_json(object, &self.fields.any_depth, people, secrets);
            }
        }
        let named = sql::param_names(system, sql);
        let person = people || beside_person(named.iter().map(|(_, column)| *column));
        let columns = (named.iter()).filter_map(|(at, c)| Some((*c, params.get(*at)?)));
        let card = holds_card(columns, false) || params.iter().any(is_card_value);
        for (index, column) in named {
            let Some(param) = params.get_mut(index) else {
                continue;
            };
            if self.fields.names(column) || (is_person_key(column, person) && hides(column, param))
            {
                self.mask_subject(param, secrets);
            } else if is_secret(column, card) && hides(column, param) {
                self.mask_secret(param, secrets);
            }
        }
    }

    /// A MongoDB statement holds its values as one JSON command parameter.
    /// Secret names and field rules apply inside it at any depth, to each
    /// string and number, so `{"email": {"$in": [...]}}` keeps its shape and
    /// a live value still matches the mask at its place. A log line gets
    /// the same rules.
    fn mask_document(&self, param: &mut Value, secrets: &mut Secrets) {
        let mut named = |name: &str, found: &mut Value| self.mask_named(name, found, secrets);
        secret_strings(param, None, false, &mut named);
        let mut leaves =
            |found: &mut Value| each_leaf(found, &mut |l| self.mask_subject(l, secrets));
        for path in &self.fields.any_depth {
            path.visit_mut(param, &mut leaves);
        }
    }

    fn mask_env_result(&self, name: &str, result: &mut Value, secrets: &mut Secrets) {
        let value = result.get_mut("ok").and_then(|ok| ok.get_mut("value"));
        if let Some(Value::String(text)) = value.filter(|v| is_secret_env(name, v)) {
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

    /// A credential header, or one that a `[redact] headers` rule names.
    fn secret_header(&self, name: &str) -> bool {
        is_secret_header(name) || (self.rules.headers.iter()).any(|h| h.eq_ignore_ascii_case(name))
    }

    fn mask_header(&self, name: &str, value: &mut String, secrets: &mut Secrets) {
        if self.secret_header(name) {
            for secret in header_secrets(name, value) {
                secrets.add(&secret, false);
                *value = value.replace(&secret, &self.mask(&secret));
            }
        }
    }

    fn mask_body(&self, body: &mut Body, secrets: &mut Secrets) {
        match body {
            Body::Json { value } => self.mask_json(value, &self.rules.fields, false, secrets),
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

    fn mask_json(&self, json: &mut Value, paths: &[JsonPath], people: bool, secrets: &mut Secrets) {
        // Secret names first: a field rule can mask a card that makes an
        // expiry secret (decision 197).
        let mut named = |name: &str, found: &mut Value| self.mask_named(name, found, secrets);
        secret_strings(json, None, people, &mut named);
        for path in paths {
            path.visit_mut(json, &mut |found| self.mask_subject(found, secrets));
        }
        self.mask_json_texts(json, secrets);
    }

    fn mask_url(&self, url: &mut String, secrets: &mut Secrets) {
        if let Some((base, query)) = url.split_once('?') {
            *url = format!("{base}?{}", self.mask_pairs(query, secrets));
        }
    }

    /// Masks each `name=value` pair whose name is secret, a person field, or
    /// a field rule's name. The mask is of the decoded value, so it matches
    /// the value where the app passes it on. All pairs are one object for a
    /// card expiry (decision 197).
    fn mask_pairs(&self, pairs: &str, secrets: &mut Secrets) -> String {
        let person = beside_person(pairs.split('&').map(|p| p.split('=').next().unwrap_or("")));
        let subject =
            |n: &str| is_person_key(n, person) || self.fields.names.iter().any(|r| r == n);
        let card = pairs_hold_card(pairs, false);
        let masked = pairs.split('&').map(|pair| match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() && subject(name) => {
                let masked = self.subject_mask(&pii::url_text(value), secrets);
                secrets.add(value, false);
                secrets.aliases.insert(value.to_owned(), masked.clone());
                format!("{name}={masked}")
            }
            Some((name, value)) if !value.is_empty() && is_secret(name, card) => {
                let decoded = pii::url_text(value);
                secrets.add(value, false);
                secrets.add(&decoded, false);
                format!("{name}={}", self.mask(&decoded))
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
        for pair in list.into_iter().flatten().filter_map(Value::as_array_mut) {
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

    /// Masks a value that a `[redact] fields` rule or a person field hides:
    /// an identity, such as an email or a name. Secret names (tokens) are not
    /// identities.
    fn mask_subject(&self, value: &mut Value, secrets: &mut Secrets) {
        match value {
            Value::String(text) if secrets.random.contains(text.as_str()) => {}
            Value::String(text) => *text = self.subject_mask(text, secrets),
            _ => {
                self.mask_value(value, secrets);
                let hex = value.as_str().and_then(mask_hex).map(str::to_owned);
                let hex = hex.filter(|h| !h.contains(char::is_uppercase));
                secrets.subjects.extend(hex);
            }
        }
    }

    /// The mask of a subject's text in its `subject_form`, which the scrub
    /// also gives the raw text: `Jane Doe` in a response gets the mask that
    /// replay sends in the request.
    fn subject_mask(&self, text: &str, secrets: &mut Secrets) -> String {
        let normal = subject_form(text);
        let masked = self.mask(&normal);
        secrets.add(text, false);
        secrets.add(&normal, false);
        if normal != text {
            secrets.aliases.insert(text.to_owned(), masked.clone());
        }
        let hex = mask_hex(&masked).filter(|h| !h.contains(char::is_uppercase));
        secrets.subjects.extend(hex.map(str::to_owned));
        masked
    }

    /// Masks a value under the secret or person name `name`.
    fn mask_named(&self, name: &str, value: &mut Value, secrets: &mut Secrets) {
        if is_person_field(name) || is_bare_name(name) {
            self.mask_subject(value, secrets);
        } else {
            self.mask_secret(value, secrets);
        }
    }

    /// Masks a value under a secret name. A card number such as `12` or
    /// `2030` is masked in place only: its scrub would mask dates and IDs.
    fn mask_secret(&self, value: &mut Value, secrets: &mut Secrets) {
        match value {
            Value::Number(number) => *value = Value::String(self.mask(&number.to_string())),
            _ => self.mask_value(value, secrets),
        }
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
/// (`fields`, `origins`, `types`) taken out. Table and column names are schema, not
/// data. A rule for `$.name` must not mask the column called `name`, or the
/// scrub replaces that word in every cached JSON key (trial 10). An
/// environment value such as a bucket name can equal a table name, and
/// seeded replay needs the real names.
fn without_schema(call: &Call, result: &mut Value, f: impl FnOnce(&mut Value)) {
    let database = matches!(call.kind(), EffectKind::Database);
    let schema = ["origins", "fields", "types"].map(|key| {
        let ok = result.get_mut("ok").and_then(Value::as_object_mut);
        let value = ok.filter(|_| database).and_then(|ok| ok.remove(key));
        value.map(|value| (key, value))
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

/// True when the secret or person name `name` hides `value`. Other numbers
/// and booleans stay: they hold no credential (`max_tokens`), and an app
/// computes with them. A person field hides a number too (a ZIP code).
fn hides(name: &str, value: &Value) -> bool {
    let card = matches!(card_field(name), Some(CardField::Cvc | CardField::Expiry));
    value.is_string() || (value.is_number() && (card || is_person_field(name)))
}

/// True when `name` is secret in an object that holds a card (`card`) or not.
pub fn is_secret(name: &str, card: bool) -> bool {
    is_secret_name(name) || (card && card_field(name) == Some(CardField::Expiry))
}

/// True when the members of one object hold a card, which makes a card
/// expiry secret (decision 197): a CVC name, a card number name with a
/// value, or a value that the card rule matches. The card can be masked
/// already, so its name or its raw value counts before any member is
/// masked. With `masked`, a mask under a name that is not secret counts as
/// well: a card that is masked now looks like a phone number or SSN mask.
pub fn holds_card<'a>(
    members: impl IntoIterator<Item = (&'a str, &'a Value)>,
    masked: bool,
) -> bool {
    let mut members = members.into_iter();
    members.any(|(name, value)| match card_field(name) {
        Some(CardField::Cvc) => true,
        Some(CardField::Number) => !value.is_null(),
        _ => is_card_value(value) || (masked && !is_secret_name(name) && is_bare_mask(value)),
    })
}

/// A mask with no email or URL form, which a card number gets.
fn is_bare_mask(value: &Value) -> bool {
    let text = value.as_str().unwrap_or_default();
    text.len() == mask::MASK_PREFIX.len() + mask::MASK_HEX_CHARS && mask_hex(text).is_some()
}

/// `holds_card` for the `name=value` pairs of one query or form body.
pub fn pairs_hold_card(pairs: &str, masked: bool) -> bool {
    let split = pairs.split('&').filter_map(|pair| pair.split_once('='));
    let decoded = |(name, value)| (name, Value::String(pii::url_text(value)));
    let pairs: Vec<(&str, Value)> = split.map(decoded).collect();
    holds_card(pairs.iter().map(|(name, value)| (*name, value)), masked)
}

pub(super) fn is_card_value(value: &Value) -> bool {
    match value {
        Value::String(text) => pii::find(text).iter().any(|f| f.kind == pii::Kind::Card),
        Value::Number(number) => pii::card_number(number).is_some(),
        _ => false,
    }
}

/// Calls `visit` with each value that the nearest secret or person name above
/// it hides, and that name. Whether an object holds a card or a person
/// (`people` is a table of people) is known before any member is masked.
fn secret_strings(
    value: &mut Value,
    inside: Option<&str>,
    people: bool,
    visit: &mut dyn FnMut(&str, &mut Value),
) {
    match value {
        Value::Object(map) => {
            // Only an object with an expiry name needs the card search.
            let expiry = map.keys().any(|k| card_field(k) == Some(CardField::Expiry));
            let members = map.iter().map(|(key, value)| (key.as_str(), value));
            let card = expiry && holds_card(members, false);
            let person = people || beside_person(map.keys().map(String::as_str));
            map.iter_mut().for_each(|(key, child)| {
                let hidden = |key: &&str| is_secret(key, card) || is_person_key(key, person);
                let name = Some(key.as_str()).filter(hidden);
                secret_strings(child, name.or(inside), people, visit);
            });
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| secret_strings(item, inside, people, visit)),
        leaf => match inside {
            Some(name) if hides(name, leaf) => visit(name, leaf),
            _ => {}
        },
    }
}

/// Calls `f` with each string and number in `value`.
fn each_leaf(value: &mut Value, f: &mut dyn FnMut(&mut Value)) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| each_leaf(item, f)),
        Value::Object(map) => map.values_mut().for_each(|item| each_leaf(item, f)),
        Value::Null | Value::Bool(_) => {}
        Value::String(_) | Value::Number(_) => f(value),
    }
}

/// Calls `f` with each string in `value`.
fn each_text(value: &mut Value, f: &mut dyn FnMut(&mut String)) {
    each_leaf(value, &mut |leaf| {
        if let Value::String(text) = leaf {
            f(text);
        }
    });
}

/// `each_leaf` for the card rule and the scrub: a typed value that holds no
/// card (`pii::holds_no_card`) and the `\x` hex bytes of the Rust SDK are
/// not visited, so they stay whole (decision 249).
fn each_card_leaf(value: &mut Value, f: &mut dyn FnMut(&mut Value)) {
    match value {
        Value::Object(_) if pii::holds_no_card(value) => {}
        Value::String(text) if defaults::is_hex_bytes(text) => {}
        Value::Array(items) => items.iter_mut().for_each(|item| each_card_leaf(item, f)),
        Value::Object(map) => map.values_mut().for_each(|item| each_card_leaf(item, f)),
        Value::Null | Value::Bool(_) => {}
        Value::String(_) | Value::Number(_) => f(value),
    }
}

/// The hex form of each random result of `capture`, and the version 4 UUID
/// form of each 16-byte one, as both SDKs make it.
pub fn random_forms(capture: &Capture) -> BTreeSet<String> {
    let mut forms = BTreeSet::new();
    let effects = capture.operations().flat_map(|op| &op.effects);
    let randoms = effects.filter(|e| matches!(e.call, Call::Random { .. }));
    for text in randoms.filter_map(|e| e.result.get("ok").and_then(Value::as_str)) {
        let bytes = hex::decode(text).ok().filter(|bytes| bytes.len() == 16);
        forms.extend(bytes.map(|bytes| uuid_form(&bytes)));
        forms.insert(text.to_owned());
    }
    forms
}

/// The version 4 UUID that both SDKs make from 16 random bytes.
pub fn uuid_form(bytes: &[u8]) -> String {
    let mut bytes = bytes.to_vec();
    (bytes[6], bytes[8]) = (bytes[6] & 0x0f | 0x40, bytes[8] & 0x3f | 0x80);
    let mut text = hex::encode(bytes);
    for at in [20, 16, 12, 8] {
        text.insert(at, '-');
    }
    text
}

/// An environment value is masked only when it is a secret (trial 16): a
/// secret name, or a value with the shape of a secret: credentials in a URL
/// or connection string, a private key, a known token format, or 20 or more
/// token characters with high entropy. So a tax rate replays as it was.
fn is_secret_env(name: &str, value: &Value) -> bool {
    let word = |w: &str| SECRET_ENV_WORDS.iter().any(|s| s.eq_ignore_ascii_case(w));
    let secret = |(k, v): (&str, &str)| !v.is_empty() && is_secret_name(k);
    let pair = |p: &str| p.split_once('=').is_some_and(secret);
    let shape = |text: &str| {
        let mut parts = text.split(|c: char| c.is_whitespace() || ";&?,".contains(c));
        url_password(text).is_some()
            || text.contains("PRIVATE KEY")
            || parts.any(|p| pair(p) || is_prefixed_token(p) || high_entropy(p))
    };
    is_secret_name(name)
        || name.split(['_', '-', '.']).any(word)
        || value.as_str().is_some_and(shape)
}

/// Base64, hex, or token characters, at least two of lower case, upper case,
/// and digits, and at least 3 bits of entropy per character. A number, a word
/// list such as `eu-west-1`, or a path stays plain.
fn high_entropy(part: &str) -> bool {
    let mut counts = [0_u32; 128];
    for b in part.bytes() {
        counts[usize::from(b & 127)] += 1;
    }
    let token = |b: u8| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b);
    let len: f64 = counts.iter().map(|&n| f64::from(n)).sum();
    let bits_of = |p: f64| -p * p.log2();
    let used = counts.iter().filter(|&&n| n > 0);
    let bits: f64 = used.map(|&n| bits_of(f64::from(n) / len)).sum();
    part.len() >= 20 && part.bytes().all(token) && char_kinds(part) >= 2 && bits >= 3.0
}

/// A word of 16 or more characters with a known token prefix.
fn is_prefixed_token(word: &str) -> bool {
    let prefixed = |prefix: &str| word.starts_with(prefix);
    word.len() >= 16 && TOKEN_PREFIXES.split_whitespace().any(prefixed)
}

/// How many of lower case, upper case, and digits `text` holds. A token has
/// two or more, a word of prose has one.
fn char_kinds(text: &str) -> usize {
    let holds = |kind: fn(&u8) -> bool| usize::from(text.bytes().any(|b| kind(&b)));
    holds(u8::is_ascii_lowercase) + holds(u8::is_ascii_uppercase) + holds(u8::is_ascii_digit)
}

fn url_password(text: &str) -> Option<&str> {
    let authority = text.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    Some(userinfo.split_once(':')?.1)
}

#[cfg(test)]
mod tests;
