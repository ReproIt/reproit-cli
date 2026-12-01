//! Redaction of the crash journal, one record at a time, before the record
//! is written. Records come in causal order, so a secret is known before a
//! later record holds it. The masks are the ones the capture redaction of
//! this process gives, and masking a mask changes nothing, so a crash capture
//! made from the journal is redacted again with no change.
//!
//! One scan finds the known secrets, their digests, the field keys of
//! `[redact] fields`, and the secret header names. Most records have no hit.
//! A hit on known secrets only, or on a rule whose value is a known secret,
//! is replaced in the bytes. Anything else is parsed and redacted with the
//! capture rules.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};

use reproit_record::effect::SECRET_HEADERS;
use reproit_record::limits::JOURNAL_SECRETS;
use reproit_record::{Call, Input, digest};
use serde_json::Value;

use super::{MIN_SCRUB_CHARS, Redactor, Secrets, header_secrets, is_masked, scrub_value};
use crate::journal::{Record, input_of};

impl Redactor {
    /// Redacts one journal record (JSON): `Borrowed` when it needs no
    /// change, `None` when it cannot be redacted and must not be written.
    /// `force` parses it whatever the scan finds: the SDKs force a record
    /// that can hold a secret no scan knows yet (an environment read, and in
    /// Node.js an HTTP call, whose header names can have capitals).
    pub fn journal<'a>(&self, json: &'a [u8], force: bool) -> Option<Cow<'a, [u8]>> {
        let journaled = self.journaled.read().ok()?;
        let parse = force || journaled.unscannable(json);
        let mut hits = Vec::new();
        journaled.patterns.search(json, |hit| hits.push(hit));
        if hits.is_empty() && !parse {
            return Some(Cow::Borrowed(json));
        }
        if !parse && let Some(done) = journaled.substitute(json, &hits) {
            return Some(done);
        }
        let mut secrets = Secrets::default();
        for (_, _, found) in &hits {
            if let Found::Secret(text) = found {
                let env_only = journaled
                    .secrets
                    .get(text)
                    .is_some_and(|known| known.env_only);
                let set = if env_only {
                    &mut secrets.env
                } else {
                    &mut secrets.everywhere
                };
                set.insert(text.clone());
            }
        }
        drop(journaled);
        self.rewrite(json, secrets).map(Cow::Owned)
    }

    /// Parses the record and redacts it with the capture rules.
    fn rewrite(&self, json: &[u8], mut secrets: Secrets) -> Option<Vec<u8>> {
        let mut record: Record = serde_json::from_slice(json).ok()?;
        let mut parsed = None;
        let mut from_env = false;
        match &mut record {
            Record::Begin { input, .. } | Record::Input { input, .. } => {
                let mut input = input_of(input.take())?;
                if let Input::Http { headers, body, .. } = &mut input {
                    self.mask_parts(headers, body, &mut secrets);
                }
                parsed = Some(input);
            }
            Record::Effect { call, result, .. } => {
                from_env = matches!(call, Call::Env { .. });
                self.mask_effect(call, result, &mut secrets);
            }
            _ => {}
        }
        let scrub = {
            let mut journaled = self.journaled.write().ok()?;
            journaled.learn(self, &secrets, from_env);
            secrets.into_scrub(&|text| journaled.mask_and_digest(self, text))
        };
        let rewritten = match (&mut record, parsed) {
            (Record::Begin { input, .. } | Record::Input { input, .. }, Some(mut parsed)) => {
                scrub.input(&mut parsed);
                *input = serde_json::to_value(parsed).ok()?;
                serde_json::to_vec(&record)
            }
            (Record::Effect { call, result, .. }, _) => {
                scrub.effect(call, result);
                serde_json::to_vec(&record)
            }
            // An end, fatal, or incomplete record: its error text can hold a
            // secret that a request carried.
            _ => {
                let mut value: Value = serde_json::from_slice(json).ok()?;
                scrub_value(&mut value, &scrub.everywhere);
                serde_json::to_vec(&value)
            }
        };
        rewritten.ok()
    }

    /// The scan patterns that changed since the last call, as `+pattern` and
    /// `-pattern`. The first call returns every pattern. The Node.js SDK
    /// keeps its own scan with these, because it writes records itself
    /// (decision 82).
    pub fn journal_changes(&self) -> Vec<String> {
        let Ok(mut journaled) = self.journaled.write() else {
            return Vec::new();
        };
        match journaled.changes.replace(Vec::new()) {
            Some(changes) => changes,
            None => (journaled.patterns.meaning.keys())
                .map(|pattern| format!("+{pattern}"))
                .collect(),
        }
    }
}

struct Known {
    /// Replaced only inside effects (decision 10).
    env_only: bool,
    mask: String,
    digest: String,
}

/// The secrets the journal redaction of this process knows, at most
/// `JOURNAL_SECRETS`. When full, the oldest secret from a request is
/// forgotten first. Secrets from the environment go last, because the app
/// reads them once and uses them for its whole life.
pub(super) struct Journaled {
    patterns: Patterns,
    secrets: HashMap<String, Known>,
    /// Each secret in the order it was found, and whether it came from the
    /// environment.
    order: VecDeque<(String, bool)>,
    /// Pattern changes for the Node.js SDK, once it asked for them.
    changes: Option<Vec<String>>,
    /// A field rule ends in an index or a wildcard, so no key finds it: every
    /// HTTP body is parsed.
    blind_fields: bool,
}

impl Journaled {
    pub(super) fn new(redactor_fields: &[reproit_record::config::JsonPath]) -> Journaled {
        let (buckets, meaning) = (HashMap::new(), HashMap::new());
        let mut patterns = Patterns {
            starts: vec![0; 1 << (HASH_BITS - 3)],
            buckets,
            meaning,
        };
        let names = redactor_fields.iter().filter_map(|path| path.last_field());
        for name in names {
            patterns.insert(json_text(name), Found::Field, None);
        }
        for name in SECRET_HEADERS {
            patterns.insert(json_text(name), Found::Header, None);
        }
        Journaled {
            patterns,
            secrets: HashMap::new(),
            order: VecDeque::new(),
            changes: None,
            blind_fields: redactor_fields
                .iter()
                .any(|path| path.last_field().is_none()),
        }
    }

    /// Only a parse can redact the record: a Node.js body (raw base64)
    /// whose bytes hold a pattern or an escape, or an HTTP body when a field
    /// rule has no key to find.
    fn unscannable(&self, json: &[u8]) -> bool {
        use base64::Engine as _;
        let find = |pattern: &[u8]| memchr::memmem::find(json, pattern);
        if self.blind_fields && find(br#""kind":"http""#).is_some() {
            return true;
        }
        let Some(at) = find(br#""raw":""#).map(|at| at + 7) else {
            return false;
        };
        let raw = json[at..]
            .split(|byte| *byte == b'"')
            .next()
            .unwrap_or_default();
        let Ok(body) = base64::engine::general_purpose::STANDARD.decode(raw) else {
            return true;
        };
        let mut hit = memchr::memchr(b'\\', &body).is_some();
        self.patterns.search(&body, |_| hit = true);
        hit
    }

    /// The record with each known secret replaced by its mask, as a parse
    /// would give it, or `None` when only a parse can tell: a rule finds a
    /// value that is not a known secret, or the record is a clock or random
    /// effect, whose result is never changed.
    fn substitute<'a>(&self, json: &'a [u8], hits: &[Hit<'_>]) -> Option<Cow<'a, [u8]>> {
        // Outside a string these bytes can only be the record kind. An
        // effect inside a row would only make more text masked.
        let effect = memchr::memmem::find(json, br#""t":"effect""#).is_some();
        let has = |kind: &[u8]| memchr::memmem::find(json, kind).is_some();
        if effect && (has(br#""kind":"clock""#) || has(br#""kind":"random""#)) {
            return None;
        }
        for &(at, pattern, found) in hits {
            let rest = &json[at + pattern.len()..];
            let secrets = match found {
                Found::Secret(_) => continue,
                // A record has no space around a colon. Without a colon the
                // name is a value, which no rule masks.
                Found::Field if !rest.starts_with(b":") || rest.starts_with(b":null") => continue,
                Found::Field => vec![simple_string(&rest[1..])?.to_owned()],
                Found::Header => {
                    let value = simple_string(rest.strip_prefix(b",")?)?;
                    header_secrets(pattern.trim_matches('"'), value)
                }
            };
            let known = |text: &String| {
                let known = self
                    .secrets
                    .get(text)
                    .filter(|known| effect || !known.env_only);
                is_masked(text) || (known.is_some() && text.chars().count() >= MIN_SCRUB_CHARS)
            };
            if !secrets.iter().all(known) {
                return None;
            }
        }
        let mut secrets: Vec<_> = (hits.iter())
            .filter_map(|&(at, pattern, found)| match found {
                Found::Secret(text) => Some((at, pattern.len(), text)),
                _ => None,
            })
            .collect();
        // Leftmost first, and the longest at one place, so a secret that
        // contains another one is replaced whole.
        secrets.sort_by_key(|&(start, len, _)| (start, std::cmp::Reverse(len)));
        let (mut out, mut at) = (Vec::new(), 0);
        for (start, len, text) in secrets {
            let known = self.secrets.get(text)?;
            if start >= at && (effect || !known.env_only) {
                out.extend_from_slice(&json[at..start]);
                out.extend_from_slice(known.mask.as_bytes());
                at = start + len;
            }
        }
        if at == 0 {
            return Some(Cow::Borrowed(json));
        }
        out.extend_from_slice(&json[at..]);
        Some(Cow::Owned(out))
    }

    fn learn(&mut self, redactor: &Redactor, secrets: &Secrets, from_env: bool) {
        for text in &secrets.everywhere {
            self.add(redactor, text, false, from_env);
        }
        for text in &secrets.env {
            self.add(redactor, text, true, true);
        }
    }

    fn add(&mut self, redactor: &Redactor, text: &str, env_only: bool, from_env: bool) {
        if let Some(known) = self.secrets.get_mut(text) {
            known.env_only &= env_only;
            return;
        }
        while self.secrets.len() >= JOURNAL_SECRETS {
            let at = self.order.iter().position(|(_, env)| !env).unwrap_or(0);
            let Some((old, _)) = self.order.remove(at) else {
                break;
            };
            if let Some(known) = self.secrets.remove(&old) {
                for pattern in [escaped(&old), Some(known.digest)].into_iter().flatten() {
                    self.patterns.remove(&pattern, self.changes.as_mut());
                }
            }
        }
        let (mask, digest) = (redactor.mask(text), digest(text.as_bytes()));
        for pattern in [escaped(text), Some(digest.clone())].into_iter().flatten() {
            let found = Found::Secret(text.to_owned());
            self.patterns.insert(pattern, found, self.changes.as_mut());
        }
        self.order.push_back((text.to_owned(), from_env));
        self.secrets.insert(
            text.to_owned(),
            Known {
                env_only,
                mask,
                digest,
            },
        );
    }

    /// The mask and digest of a secret, from the cache when it is known.
    fn mask_and_digest(&self, redactor: &Redactor, text: &str) -> (String, String) {
        match self.secrets.get(text) {
            Some(known) => (known.mask.clone(), known.digest.clone()),
            None => (redactor.mask(text), digest(text.as_bytes())),
        }
    }
}

/// The text of a JSON string that starts `bytes`, when it has no escapes.
fn simple_string(bytes: &[u8]) -> Option<&str> {
    let rest = bytes.strip_prefix(b"\"")?;
    let end = memchr::memchr2(b'"', b'\\', rest)?;
    (rest[end] == b'"').then(|| std::str::from_utf8(&rest[..end]).ok())?
}

/// A secret as it appears inside a JSON string, when it is long enough to
/// search for.
fn escaped(text: &str) -> Option<String> {
    (text.chars().count() >= MIN_SCRUB_CHARS).then(|| {
        let quoted = json_text(text);
        quoted[1..quoted.len() - 1].to_owned()
    })
}

/// A string as JSON, with its quotes.
fn json_text(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

/// What a scan pattern found.
enum Found {
    /// The key of a `[redact] fields` rule.
    Field,
    /// A secret header name.
    Header,
    /// A known secret, or its digest.
    Secret(String),
}

/// Where a pattern starts, the pattern, and what it means.
type Hit<'p> = (usize, &'p str, &'p Found);

/// Bits of the hash of a pattern's first four bytes.
const HASH_BITS: u32 = 18;

/// Finds many patterns in one pass: a rolling hash of the last four bytes
/// selects the few patterns to compare. `src/redact.ts` in the Node.js SDK
/// does the same over UTF-16 units.
struct Patterns {
    /// One bit for each hash that a pattern starts with. A bitmap stays in
    /// the CPU cache, which a table of counts did not.
    starts: Vec<u8>,
    buckets: HashMap<u32, Vec<String>>,
    meaning: HashMap<String, Found>,
}

fn roll(hash: u32, byte: u8) -> u32 {
    ((hash << 5) ^ u32::from(byte)) & ((1 << HASH_BITS) - 1)
}

impl Patterns {
    fn insert(&mut self, pattern: String, found: Found, changes: Option<&mut Vec<String>>) {
        if pattern.len() < 4 || self.meaning.contains_key(&pattern) {
            return;
        }
        let hash = pattern.bytes().take(4).fold(0, roll);
        self.starts[(hash >> 3) as usize] |= 1 << (hash & 7);
        self.buckets.entry(hash).or_default().push(pattern.clone());
        if let Some(changes) = changes {
            changes.push(format!("+{pattern}"));
        }
        self.meaning.insert(pattern, found);
    }

    fn remove(&mut self, pattern: &str, changes: Option<&mut Vec<String>>) {
        if self.meaning.remove(pattern).is_none() {
            return;
        }
        let hash = pattern.bytes().take(4).fold(0, roll);
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            bucket.retain(|other| other != pattern);
            if bucket.is_empty() {
                self.starts[(hash >> 3) as usize] &= !(1 << (hash & 7));
            }
        }
        if let Some(changes) = changes {
            changes.push(format!("-{pattern}"));
        }
    }

    fn search<'p>(&'p self, bytes: &[u8], mut each: impl FnMut(Hit<'p>)) {
        let mut hash = 0;
        for (index, byte) in bytes.iter().enumerate() {
            hash = roll(hash, *byte);
            if index < 3 || self.starts[(hash >> 3) as usize] & (1 << (hash & 7)) == 0 {
                continue;
            }
            for pattern in self.buckets.get(&hash).into_iter().flatten() {
                if bytes[index - 3..].starts_with(pattern.as_bytes()) {
                    each((index - 3, pattern, &self.meaning[pattern]));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use reproit_record::config::JsonPath;
    use reproit_record::digest;
    use reproit_record::effect::SECRET_HEADERS;
    use reproit_record::limits::JOURNAL_SECRETS;
    use serde_json::{Value, json};

    use super::Redactor;

    fn redactor() -> Redactor {
        let fields = ["$.email", "$.password", "$.token"]
            .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
            .to_vec();
        Redactor::with_test_key([7; 32], fields)
    }

    fn effect(kind: &str, call: Value, result: Value) -> String {
        let mut record = json!({"t": "effect", "id": "h1", "call": {"kind": kind}});
        (record["call"]["call"], record["result"]) = (call, result);
        record.to_string()
    }

    /// Records in the order an SDK journals them, with the request body as
    /// the Node.js SDK writes it (raw base64).
    #[test]
    fn journal_records_are_redacted_with_the_capture_masks() {
        use base64::Engine as _;
        let redactor = redactor();
        let (token, email, password) = ("tok-auth-9f8e7d", "alice@corp.io", "env-pw-5ecret");
        let body = json!({"email": email, "password": "hunter22"}).to_string();
        let raw = base64::engine::general_purpose::STANDARD.encode(body);
        let begin = json!({"t": "begin", "id": "h1", "name": "POST /login", "parent": null,
            "input": {"kind": "http", "input": {"method": "POST", "path": "/login",
            "headers": [["authorization", format!("Bearer {token}")]],
            "body": {"raw": raw, "content_type": "application/json"}}}});
        let url = format!("postgres://app:{password}@db/x");
        let (token_digest, key_digest) = (digest(token.as_bytes()), digest(password.as_bytes()));
        let records = [
            (begin.to_string(), true),
            (
                effect(
                    "env",
                    json!({"name": "DATABASE_URL"}),
                    json!({"ok": {"value": url}}),
                ),
                true,
            ),
            (
                effect(
                    "database",
                    json!({"sql": "SELECT 1", "params": [email]}),
                    json!({"ok": {"rows": [{"id": 1, "email": email}]}}),
                ),
                false,
            ),
            (
                effect(
                    "cache",
                    json!({"command": "GET", "args": [format!("session:{token}")]}),
                    json!({"ok": null}),
                ),
                false,
            ),
            (
                effect(
                    "crypto",
                    json!({"op": "jwt_verify", "input_digest": token_digest,
                    "key_digest": key_digest}),
                    json!({"ok": true}),
                ),
                false,
            ),
            (
                json!({"t": "end", "id": "h1", "status": 500, "error": {"error_type": "E",
                    "frame": "", "route": "POST /login", "message": format!("bad {token}")}})
                .to_string(),
                false,
            ),
        ];
        let mut written = String::new();
        for (json, force) in records {
            let out = redactor.journal(json.as_bytes(), force).unwrap();
            // Masking a mask changes nothing, so a crash capture made from the
            // journal is redacted again with the same result.
            assert_eq!(
                redactor.journal(&out, force).unwrap().as_ref(),
                out.as_ref()
            );
            // The bytes replacement gives what the parse gives.
            let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
            let parsed = redactor.journal(json.as_bytes(), true).unwrap();
            assert_eq!(value(&out), value(&parsed), "{json}");
            written.push_str(std::str::from_utf8(&out).unwrap());
        }
        for secret in [
            token,
            email,
            "hunter22",
            password,
            &token_digest,
            &key_digest,
        ] {
            assert!(!written.contains(secret), "{secret} leaked: {written}");
        }
        for secret in [token, email, password, url.as_str()] {
            let mask = redactor.mask(secret);
            assert!(written.contains(&mask), "no {mask} in {written}");
        }
        let clock = effect("clock", json!({"source": "wall"}), json!({"ok": 5}));
        let unchanged = redactor.journal(clock.as_bytes(), false);
        assert!(matches!(unchanged, Some(Cow::Borrowed(_))));
    }

    #[test]
    fn journal_secrets_hold_at_and_beyond_their_bound() {
        assert_eq!(JOURNAL_SECRETS, 4_096);
        let redactor = redactor();
        let begin = |token: &str| {
            json!({"t": "begin", "id": "h1", "name": "GET /", "parent": null,
                "input": {"kind": "http", "input": {"method": "GET", "path": "/",
                "headers": [["authorization", format!("Bearer {token}")]],
                "body": {"encoding": "empty"}}}})
            .to_string()
        };
        let cache = |text: &str| {
            effect(
                "cache",
                json!({"command": "GET", "args": [text]}),
                json!({"ok": null}),
            )
        };
        let changed = |json: String| {
            matches!(
                redactor.journal(json.as_bytes(), false),
                Some(Cow::Owned(_))
            )
        };
        let env = effect(
            "env",
            json!({"name": "API_KEY"}),
            json!({"ok": {"value": "env-key-01"}}),
        );
        redactor.journal(env.as_bytes(), true);
        // The first call gives every pattern: the header names, field keys,
        // and the environment value with its digest.
        let first = redactor.journal_changes();
        assert_eq!(first.len(), SECRET_HEADERS.len() + 3 + 2, "{first:?}");
        for index in 0..JOURNAL_SECRETS - 1 {
            redactor.journal(begin(&format!("token-{index:05}")).as_bytes(), true);
        }
        assert!(
            changed(cache("token-00000")),
            "at the bound every secret is known"
        );
        redactor.journal(begin("token-extra").as_bytes(), true);
        assert!(
            !changed(cache("token-00000")),
            "beyond it the oldest request secret goes"
        );
        assert!(changed(cache("token-00001")) && changed(cache("token-extra")));
        assert!(changed(cache("env-key-01")), "an environment secret stays");
        let log = redactor.journal_changes();
        assert!(log.contains(&"-token-00000".to_owned()), "{log:?}");
        assert!(log.contains(&"+token-extra".to_owned()));
    }
}
