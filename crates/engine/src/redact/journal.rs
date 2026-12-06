//! Redaction of the crash journal, one record at a time, before the record
//! is written, with the masks of capture redaction. Records come in causal
//! order, so a secret is known before a later record holds it. One scan
//! finds known secrets, their digests, rule keys, and secret header names.
//! Most records have no hit. A hit on known secrets only is replaced in the
//! bytes. Anything else is parsed and redacted with the capture rules.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use reproit_record::config::{JsonPath, Redact};
use reproit_record::effect::{
    PERSON_ENDS, PERSON_FIELDS, PERSON_WORDS, SECRET_HEADERS, SECRET_WORDS,
};
use reproit_record::limits::JOURNAL_SECRETS;
use reproit_record::{Call, digest};
use serde_json::Value;

use super::mask::{MASK_HEX_CHARS, MASK_PREFIX};
use super::scrub::{MIN_SCRUB_CHARS, input_parts, replace_all};
use super::{Redactor, Secrets, each_leaf, header_secrets, is_masked, pii, scrub_value, shape};
use crate::journal::SUBJECT_BYTES;
use crate::journal::{Record, input_of};

impl Redactor {
    /// Redacts one journal record (JSON): `Borrowed` when it needs no
    /// change, `None` when it cannot be redacted and must not be written.
    /// `force` parses it whatever the scan finds: the SDKs force a record
    /// that can hold a secret no scan knows yet (an environment read).
    pub fn journal<'a>(&self, json: &'a [u8], force: bool) -> Option<Cow<'a, [u8]>> {
        let journaled = self.journaled.read().ok()?;
        // Personal data has no fixed pattern to substitute: only a parse finds
        // it, so `substitute` never sees a record that holds some.
        let parse = force || journaled.unscannable(json) || pii::has_any(json);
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
                let env_only = journaled.secrets.get(text).is_some_and(|k| k.env_only);
                secrets.add(text, env_only);
            }
        }
        drop(journaled);
        self.rewrite(json, secrets).map(Cow::Owned)
    }

    /// The subject masks in a record that `journal` redacted, for its clear
    /// frame (decision 176): only masks this redaction made for a subject,
    /// and only with a deployment key, as in `redact`.
    pub fn journal_subjects(&self, redacted: &[u8]) -> Vec<[u8; SUBJECT_BYTES]> {
        let mut found = Vec::new();
        let masks = memchr::memmem::find_iter(redacted, MASK_PREFIX.as_bytes()).filter_map(|at| {
            let start = at + MASK_PREFIX.len();
            subject_bytes(redacted.get(start..start + MASK_HEX_CHARS)?)
        });
        // Most records hold no mask, and those need no lock.
        let mut masks = masks.filter(|_| self.key_id.is_some()).peekable();
        if masks.peek().is_none() {
            return found;
        }
        let Ok(journaled) = self.journaled.read() else {
            return found;
        };
        for mask in masks {
            if journaled.subjects.contains(&mask) && !found.contains(&mask) {
                found.push(mask);
            }
        }
        found
    }

    fn rewrite(&self, json: &[u8], mut secrets: Secrets) -> Option<Vec<u8>> {
        let mut record: Record = serde_json::from_slice(json).ok()?;
        let (mut parsed, mut other, mut from_env) = (None, None, false);
        match &mut record {
            Record::Begin { input, name, .. } | Record::Input { input, name, .. } => {
                let mut input = input_of(input.take())?;
                self.mask_input(&mut input, &mut secrets);
                self.pii_text(name, &mut secrets);
                input_parts(&mut input, &mut |part| self.pii_part(part, &mut secrets));
                parsed = Some(input);
            }
            Record::Effect { call, result, .. } => {
                from_env = matches!(call, Call::Env { .. });
                self.mask_effect(call, result, &mut secrets);
                self.pii_effect(call, result, &mut secrets);
            }
            _ => {
                let value: Value = serde_json::from_slice(json).ok()?;
                for (_, text) in app_fields(&value) {
                    self.pii_json(text, &mut secrets);
                }
                other = Some(value);
            }
        }
        self.journaled.write().ok()?.learn(self, &secrets, from_env);
        let scrub = secrets.into_scrub(self);
        // A Node.js name is the request line, with its query.
        if let Record::Begin { name, .. } | Record::Input { name, .. } = &mut record {
            *name = replace_all(name, &scrub.everywhere);
        }
        match (&mut record, parsed) {
            (Record::Begin { input, .. } | Record::Input { input, .. }, Some(mut parsed)) => {
                scrub.input(&mut parsed);
                *input = serde_json::to_value(parsed).ok()?;
            }
            (Record::Effect { call, result, .. }, _) => scrub.effect(call, result),
            // An end, fatal, or incomplete record: its error text can hold a
            // secret that a request carried.
            _ => {
                let mut value = other?;
                if let Value::Object(map) = &mut value {
                    let fields = map.iter_mut().filter(|(key, _)| !is_recorder_key(key));
                    fields.for_each(|(_, text)| scrub_value(text, &scrub.everywhere));
                }
                return serde_json::to_vec(&value).ok();
            }
        }
        serde_json::to_vec(&record).ok()
    }
}

struct Known {
    /// Replaced only inside effects (decision 10).
    env_only: bool,
    mask: String,
}

/// The secrets the journal redaction of this process knows, at most
/// `JOURNAL_SECRETS`. When full, the oldest secret from a request is
/// forgotten first. Secrets from the environment go last, because the app
/// reads them once and uses them for its whole life.
pub(super) struct Journaled {
    patterns: Patterns,
    secrets: HashMap<String, Known>,
    /// Each secret in the order it was found, and if it came from the environment.
    order: VecDeque<(String, bool)>,
    /// A field rule ends in an index or a wildcard, so no key finds it: every
    /// HTTP body is parsed.
    blind_fields: bool,
    /// The subject masks this redaction made, at most `JOURNAL_SECRETS`.
    subjects: HashSet<[u8; SUBJECT_BYTES]>,
    subject_order: VecDeque<[u8; SUBJECT_BYTES]>,
}

impl Journaled {
    pub(super) fn new(rules: &Redact) -> Journaled {
        let mut patterns = Patterns {
            starts: vec![0; 1 << (HASH_BITS - 3)],
            ..Patterns::default()
        };
        for name in rules.fields.iter().filter_map(JsonPath::last_field) {
            patterns.insert(json_text(name), Found::Field);
            // The key inside JSON text in a string (a cached row). Only a
            // parse finds its value there.
            let escaped = json_text(&json_text(name));
            patterns.insert(escaped[1..escaped.len() - 1].to_owned(), Found::Name);
            // A column in SQL text names a positional parameter.
            for prefix in ["", " ", "(", ","] {
                patterns.insert(format!("{prefix}{name}"), Found::Column);
            }
            for prefix in ['?', '&'] {
                patterns.insert(format!("{prefix}{name}="), Found::Name);
            }
        }
        let headers = rules.headers.iter().map(String::as_str);
        for name in SECRET_HEADERS.iter().copied().chain(headers) {
            patterns.insert(json_text(name), Found::Header);
        }
        // Each word with `_`, `-`, `.`, or nothing between its parts, as
        // `is_secret_name` reads it. `session` and `sid` alone are secret only
        // as a whole name, so `session:<id>` cache keys do not make every
        // request parse.
        let forms = SECRET_WORDS
            .iter()
            .flat_map(|w| ["_", "-", ".", ""].map(|by| w.replace('_', by)));
        for word in forms.chain(["\"session\"", "session=", "\"sid\"", "sid="].map(String::from)) {
            if word.len() >= 4 {
                patterns.insert(word, Found::Name);
                continue;
            }
            // `cvv` and `cvc` are short: as a key's start or end, a query
            // name, or in brackets (`card[cvc]`, `card%5Bcvc%5D`). A card
            // expiry is secret only next to a CVC, a card number name, or a
            // card, which `pii::has_any` finds, so it needs no pattern.
            for (start, end) in [("\"", ""), ("", "\""), ("", "="), ("[", ""), ("5B", "")] {
                patterns.insert(format!("{start}{word}{end}"), Found::Name);
            }
        }
        for word in person_words() {
            if word.len() >= 4 {
                patterns.insert(word, Found::Name);
                continue;
            }
            // `zip` and `dob` as a key's start, a query name, or an SQL
            // column. Not `zip"`, which every `gzip` header value holds.
            for (start, end) in [
                ("\"", ""),
                ("?", "="),
                ("&", "="),
                ("(", ""),
                (",", ""),
                (" ", ""),
            ] {
                patterns.insert(format!("{start}{word}{end}"), Found::Name);
            }
        }
        Journaled {
            patterns,
            secrets: HashMap::new(),
            order: VecDeque::new(),
            blind_fields: rules.fields.iter().any(|path| path.last_field().is_none()),
            subjects: HashSet::new(),
            subject_order: VecDeque::new(),
        }
    }

    pub(super) fn mask_known(&self, value: &mut Value) {
        each_leaf(value, &mut |leaf| {
            if let Value::String(text) = leaf
                && let Some(known) = self.secrets.get(text.as_str())
            {
                text.clone_from(&known.mask);
            }
        });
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
        let raw = json[at..].split(|b| *b == b'"').next().unwrap_or_default();
        let Ok(body) = base64::engine::general_purpose::STANDARD.decode(raw) else {
            return true;
        };
        let mut hit = memchr::memchr(b'\\', &body).is_some() || pii::has_any(&body);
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
        let has = |kind: &[u8]| memchr::memmem::find(json, kind).is_some();
        let effect = has(br#""t":"effect""#);
        if effect && (has(br#""kind":"clock""#) || has(br#""kind":"random""#)) {
            return None;
        }
        // Capture redaction never masks SQL text (an environment value can
        // also be a table name), so the journal does not either.
        let database = effect && has(br#""kind":"database""#);
        let sql = database.then(|| string_span(json, br#""sql":"#)).flatten();
        let in_sql = |at| sql.is_some_and(|(start, end)| (start..end).contains(&at));
        let usable = |known: &Known| effect || !known.env_only;
        let known = |text: &String| {
            let long = text.chars().count() >= MIN_SCRUB_CHARS;
            is_masked(text) || (long && self.secrets.get(text).is_some_and(usable))
        };
        // A rule name in the recorder's own parts needs no parse. A known
        // secret there is still replaced.
        let rules_hit = hits.iter().any(|hit| !matches!(hit.2, Found::Secret(_)));
        let recorder = rules_hit.then(|| shape::recorder_parts(json, database));
        let parts = recorder.unwrap_or_default();
        let held = |at, len| {
            parts
                .iter()
                .any(|part| part.contains(&at) && at + len <= part.end)
        };
        let mut spans = Vec::new();
        for &(at, pattern, found) in hits {
            let rest = &json[at + pattern.len()..];
            let secrets = match found {
                Found::Secret(_) if in_sql(at) => continue,
                // An environment value outside an effect stays, here and in
                // a parse. The app's own port in each Host header made every
                // request parse, because the port is all digits.
                Found::Secret(text) if self.secrets.get(text).is_some_and(|k| !usable(k)) => {
                    continue;
                }
                // Digits can be a JSON number, which a mask in its bytes
                // makes invalid JSON. Only the parse replaces a number.
                Found::Secret(text) if text.bytes().all(|b| b.is_ascii_digit()) => return None,
                Found::Secret(text) => {
                    spans.push((at, pattern.len(), text));
                    continue;
                }
                _ if held(at, pattern.len()) => continue,
                Found::Name => return None,
                Found::Column if database => return None,
                Found::Column => continue,
                // A record has no space around a colon. Without a colon the
                // name is a value, which no rule masks.
                Found::Field if !rest.starts_with(b":") || rest.starts_with(b":null") => continue,
                Found::Field => vec![simple_string(&rest[1..])?.to_owned()],
                Found::Header => {
                    let value = simple_string(rest.strip_prefix(b",")?)?;
                    header_secrets(pattern.trim_matches('"'), value)
                }
            };
            secrets.iter().all(known).then_some(())?;
        }
        // Leftmost first, and the longest at one place, so a secret that
        // contains another one is replaced whole.
        spans.sort_by_key(|&(start, len, _)| (start, std::cmp::Reverse(len)));
        let (mut out, mut at) = (Vec::new(), 0);
        for (start, len, text) in spans {
            let known = self.secrets.get(text)?;
            if start >= at && usable(known) {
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
        // Masks with a key per process name no subject (as in `redact`).
        let subjects = secrets
            .subjects
            .iter()
            .filter(|_| redactor.key_id.is_some());
        for subject in subjects.filter_map(|hex| subject_bytes(hex.as_bytes())) {
            if !self.subjects.insert(subject) {
                continue;
            }
            self.subject_order.push_back(subject);
            if self.subject_order.len() > JOURNAL_SECRETS
                && let Some(old) = self.subject_order.pop_front()
            {
                self.subjects.remove(&old);
            }
        }
        // An alias has its own mask, the value's mask in the alias's encoding.
        // It goes first, because a rule can also add the alias as a value.
        for (alias, mask) in &secrets.aliases {
            self.add(alias, mask.clone(), false, from_env);
        }
        for (set, env_only) in [(&secrets.everywhere, false), (&secrets.env, true)] {
            for text in set {
                self.add(text, redactor.mask(text), env_only, from_env || env_only);
            }
        }
    }

    fn add(&mut self, text: &str, mask: String, env_only: bool, from_env: bool) {
        if let Some(known) = self.secrets.get_mut(text) {
            known.env_only &= env_only;
            return;
        }
        while self.secrets.len() >= JOURNAL_SECRETS {
            let at = self.order.iter().position(|(_, env)| !env).unwrap_or(0);
            let Some((old, _)) = self.order.remove(at) else {
                break;
            };
            self.secrets.remove(&old);
            for pattern in patterns_of(&old) {
                self.patterns.remove(&pattern);
            }
        }
        for pattern in patterns_of(text) {
            self.patterns
                .insert(pattern, Found::Secret(text.to_owned()));
        }
        self.order.push_back((text.to_owned(), from_env));
        self.secrets
            .insert(text.to_owned(), Known { env_only, mask });
    }
}

/// Each person field name (decision 221) with `_`, `-`, `.`, or nothing
/// between its parts, as `is_person_field` reads it.
fn person_words() -> impl Iterator<Item = String> {
    let names = PERSON_WORDS.iter().map(|word| format!("{word}_name"));
    let words = PERSON_FIELDS.iter().map(|w| (*w).to_owned()).chain(names);
    let forms = words.flat_map(|w| ["_", "-", ".", ""].map(|by| w.replace('_', by)));
    forms.chain(PERSON_ENDS.iter().map(|word| (*word).to_owned()))
}

/// The recorder's own fields of an end, fatal, or incomplete record. A time
/// `at_us` of 13 digits or more can pass the Luhn check of a card number,
/// and a mask in its place would break the record. Every other field (the
/// error, the reason, and any field this list does not know) is read.
fn is_recorder_key(key: &str) -> bool {
    matches!(key, "t" | "id" | "status" | "at_us")
}

fn app_fields(record: &Value) -> impl Iterator<Item = (&String, &Value)> {
    let map = record.as_object().into_iter().flatten();
    map.filter(|(key, _)| !is_recorder_key(key))
}

/// A subject mask's hex is lowercase.
fn subject_bytes(hex_text: &[u8]) -> Option<[u8; SUBJECT_BYTES]> {
    let mut subject = [0_u8; SUBJECT_BYTES];
    let lower = hex_text.iter().all(|b| !b.is_ascii_uppercase());
    (lower && hex::decode_to_slice(hex_text, &mut subject).is_ok()).then_some(subject)
}

/// The byte range of the JSON string value after `key`, escapes included.
fn string_span(json: &[u8], key: &[u8]) -> Option<(usize, usize)> {
    let quote = memchr::memmem::find(json, key)? + key.len();
    Some((quote + 1, shape::string_end(json, quote)? - 1))
}

/// The text of a JSON string that starts `bytes`, when it has no escapes.
fn simple_string(bytes: &[u8]) -> Option<&str> {
    let rest = bytes.strip_prefix(b"\"")?;
    let end = memchr::memchr2(b'"', b'\\', rest)?;
    (rest[end] == b'"').then(|| std::str::from_utf8(&rest[..end]).ok())?
}

/// The scan patterns of a secret: its text as it appears inside a JSON
/// string when it is long enough to search for, and its digest.
fn patterns_of(text: &str) -> impl Iterator<Item = String> {
    let long = text.chars().count() >= MIN_SCRUB_CHARS;
    let quoted = json_text(text);
    let escaped = long.then(|| quoted[1..quoted.len() - 1].to_owned());
    escaped.into_iter().chain([digest(text.as_bytes())])
}

fn json_text(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

enum Found {
    /// The key of a `[redact] fields` rule.
    Field,
    Header,
    /// A part of a secret name (`token`), or a field rule's query name: the
    /// value is not at a known place.
    Name,
    /// A field rule's name as a column in SQL text.
    Column,
    /// A known secret or its digest.
    Secret(String),
}

/// Where a pattern starts, the pattern, and what it found.
type Hit<'p> = (usize, &'p str, &'p Found);

const HASH_BITS: u32 = 18;

/// Finds many patterns in one pass: a rolling hash of the last four bytes
/// selects the few patterns to compare. A pattern is found by the four bytes
/// at its anchor, where the fewest other patterns are: all digests start
/// `sha256:`, and many emails start alike. One bucket of thousands of secrets
/// made each scan and each forgotten secret slow (decision 209).
#[derive(Default)]
struct Patterns {
    /// One bit for each hash an anchor has: a bitmap stays in cache.
    starts: Vec<u8>,
    /// The patterns by the hash at their anchor, with the anchor's offset.
    buckets: HashMap<u32, Vec<(String, usize)>>,
    meaning: HashMap<String, (Found, u32)>,
}

/// The hash ignores ASCII case, because a name is secret in any case. `| 0x20`
/// also folds some punctuation, which costs only a compare.
fn roll(hash: u32, byte: u8) -> u32 {
    ((hash << 5) ^ u32::from(byte | 0x20)) & ((1 << HASH_BITS) - 1)
}

impl Patterns {
    fn insert(&mut self, pattern: String, found: Found) {
        if pattern.len() < 4 || self.meaning.contains_key(&pattern) {
            return;
        }
        let four = pattern.as_bytes().windows(4);
        let hashes: Vec<u32> = four.map(|w| w.iter().copied().fold(0, roll)).collect();
        // The first unused hash (`None`), or else the one with the fewest patterns.
        let size = |at: &usize| (self.used(hashes[*at])).then(|| self.buckets[&hashes[*at]].len());
        let offset = (0..hashes.len()).min_by_key(size).unwrap_or(0);
        let hash = hashes[offset];
        self.starts[(hash >> 3) as usize] |= 1 << (hash & 7);
        let bucket = self.buckets.entry(hash).or_default();
        bucket.push((pattern.clone(), offset));
        self.meaning.insert(pattern, (found, hash));
    }

    /// Removes a known secret's pattern. A rule's pattern stays, also when a
    /// secret has the same text (a password `password`).
    fn remove(&mut self, pattern: &str) {
        let Some(&(Found::Secret(_), hash)) = self.meaning.get(pattern) else {
            return;
        };
        self.meaning.remove(pattern);
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            bucket.retain(|(other, _)| other != pattern);
            if bucket.is_empty() {
                self.starts[(hash >> 3) as usize] &= !(1 << (hash & 7));
            }
        }
    }

    /// A pattern's anchor has this hash. Set bits mark non-empty buckets.
    fn used(&self, hash: u32) -> bool {
        self.starts[(hash >> 3) as usize] & (1 << (hash & 7)) != 0
    }

    fn search<'p>(&'p self, bytes: &[u8], mut each: impl FnMut(Hit<'p>)) {
        let mut hash = 0;
        for (index, byte) in bytes.iter().enumerate() {
            hash = roll(hash, *byte);
            if index < 3 || !self.used(hash) {
                continue;
            }
            for (pattern, offset) in self.buckets.get(&hash).into_iter().flatten() {
                let Some(start) = (index - 3).checked_sub(*offset) else {
                    continue;
                };
                let at = bytes[start..].get(..pattern.len()).unwrap_or_default();
                if at.eq_ignore_ascii_case(pattern.as_bytes()) {
                    let found = &self.meaning[pattern].0;
                    if !matches!(found, Found::Secret(_)) || at == pattern.as_bytes() {
                        each((start, pattern, found));
                    }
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

    trait Snapshot {
        fn journal_patterns(&self) -> Vec<String>;
    }

    impl Snapshot for Redactor {
        /// Each scan pattern that the journal now has.
        fn journal_patterns(&self) -> Vec<String> {
            let journaled = self.journaled.read().unwrap();
            journaled.patterns.meaning.keys().cloned().collect()
        }
    }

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

    /// Regression (step 12 crash test): an environment value that is also a
    /// table name (`S3_BUCKET=attachments`) is masked in parameters but not
    /// in SQL text, as in capture redaction, so a journal capture replays.
    #[test]
    fn sql_text_keeps_an_environment_value() {
        let redactor = redactor();
        let env = effect(
            "env",
            json!({"name": "S3_SECRET"}),
            json!({"ok": {"value": "attachments"}}),
        );
        redactor.journal(env.as_bytes(), true).unwrap();
        let sql = "CREATE TABLE IF NOT EXISTS attachments (id bigint)";
        let query = effect(
            "database",
            json!({"sql": sql, "params": ["attachments"]}),
            json!({"ok": {"rows": []}}),
        );
        for force in [false, true] {
            let out: Value =
                serde_json::from_slice(&redactor.journal(query.as_bytes(), force).unwrap())
                    .unwrap();
            assert_eq!(out["call"]["call"]["sql"], sql, "force {force}");
            assert!(
                crate::redact::is_masked(out["call"]["call"]["params"][0].as_str().unwrap()),
                "force {force}"
            );
        }
    }

    /// Regression (decision 209): every digest starts `sha256:`, so all
    /// known secrets were in one bucket, and each scan and forgotten secret
    /// compared thousands. They spread over buckets, and each is still found
    /// at the start of the bytes, after it, and no more once forgotten.
    #[test]
    fn secrets_with_one_start_spread_over_buckets_and_are_found() {
        use super::{Found, HASH_BITS, Patterns};
        let mut patterns = Patterns {
            starts: vec![0; 1 << (HASH_BITS - 3)],
            ..Patterns::default()
        };
        let texts: Vec<String> = (0..JOURNAL_SECRETS)
            .map(|n| digest(format!("buyer{n}@example.test").as_bytes()))
            .collect();
        for text in &texts {
            patterns.insert(text.clone(), Found::Secret(text.clone()));
        }
        assert!(patterns.buckets.values().all(|bucket| bucket.len() <= 2));
        let hits = |bytes: &str, patterns: &Patterns| {
            let mut found = Vec::new();
            patterns.search(bytes.as_bytes(), |(at, pattern, _)| {
                found.push((at, pattern.to_owned()));
            });
            found
        };
        assert_eq!(hits(&texts[7], &patterns), [(0, texts[7].clone())]);
        let line = format!("\"{}\"", texts[JOURNAL_SECRETS - 1]);
        assert_eq!(
            hits(&line, &patterns),
            [(1, texts[JOURNAL_SECRETS - 1].clone())]
        );
        patterns.remove(&texts[7]);
        assert_eq!(hits(&texts[7], &patterns), []);
    }

    /// Regression (decision 189): the app reads its port from the
    /// environment, and each request has the port in its Host header. A
    /// secret of digits made each request record parse, also where the port
    /// stays. Inside an effect the port is still masked. Since decision 208
    /// only a secret is masked, so the digits are under a secret name.
    #[test]
    fn an_environment_number_outside_an_effect_needs_no_parse() {
        let redactor = redactor();
        let port = effect(
            "env",
            json!({"name": "PORT_SECRET"}),
            json!({"ok": {"value": "18292"}}),
        );
        redactor.journal(port.as_bytes(), true).unwrap();
        let begin = json!({"t": "begin", "id": "h1", "name": "GET /todos", "parent": null,
            "input": {"kind": "http", "input": {"method": "GET", "path": "/todos",
            "headers": [["host", "127.0.0.1:18292"]], "body": {"encoding": "empty"}}}})
        .to_string();
        let out = redactor.journal(begin.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)), "the record was parsed");
        let parsed = redactor.journal(begin.as_bytes(), true).unwrap();
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        assert_eq!(value(&out), value(&parsed), "the parse keeps the port too");
        let query = effect(
            "database",
            json!({"sql": "SELECT $1", "params": ["18292"]}),
            json!({"ok": {"rows": []}}),
        );
        let out = redactor.journal(query.as_bytes(), false).unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        assert!(!text.contains("18292"), "{text}");
        assert!(text.contains(&redactor.mask("18292")), "{text}");
    }

    /// Decision 209: the Node.js SDK writes an outbound HTTP record scanned,
    /// not always parsed. Secrets the journal has not seen, in secret headers
    /// (in any case), a secret body key, a set-cookie, a secret query name,
    /// and a token key in the answer, are still masked, as a parse masks them.
    #[test]
    fn a_scanned_http_record_masks_new_secrets_as_a_parse_does() {
        let redactor = redactor();
        let call = json!({"method": "POST", "url": "http://pay.test/c?api_key=q-key-1a2b3c4d",
            "headers": [["Authorization", "Bearer h-bearer-5a6b7c8d"],
                ["cookie", "sid=h-cookie-1e2f3a4b"], ["x-api-key", "h-api-key-9c8d7e6f"]],
            "body": {"encoding": "json", "value": {"amount": 5, "apiKey": "b-key-3c4d5e6f"}}});
        let result = json!({"ok": {"status": 200, "headers": [["content-type", "application/json"],
            ["set-cookie", "session=r-cookie-7a8b9c0d; HttpOnly"]],
            "body": {"encoding": "json", "value": {"accessToken": "r-token-2b3c4d5e"}}}});
        let json = effect("http", call, result);
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        let parsed = redactor.journal(json.as_bytes(), true).unwrap();
        assert_eq!(out.as_ref(), parsed.as_ref());
        let text = std::str::from_utf8(&out).unwrap();
        for secret in [
            "q-key",
            "h-bearer",
            "h-cookie",
            "h-api-key",
            "b-key",
            "r-cookie",
            "r-token",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        // A plain call with no secret is written as it is, with no parse.
        let plain = effect(
            "http",
            json!({"method": "GET", "url": "http://pay.test/status/7", "headers": [],
                "body": {"encoding": "empty"}}),
            json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "json",
                "value": {"paid": false}}}}),
        );
        let out = redactor.journal(plain.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        // Names that `is_secret_name` finds with no other hit: a dot
        // between the parts of a word, and `sid` as a whole name.
        for (name, secret) in [("private.key", "p-key-4d5e6f7a"), ("sid", "s-id-8b9c0d1e")] {
            let value = json!({"ok": {"status": 200, "headers": [],
                "body": {"encoding": "json", "value": {name: secret}}}});
            let call = json!({"method": "GET", "url": "http://pay.test/", "headers": [],
                "body": {"encoding": "empty"}});
            let json = effect("http", call, value);
            let out = redactor.journal(json.as_bytes(), false).unwrap();
            let text = std::str::from_utf8(&out).unwrap();
            assert!(!text.contains(secret), "{name} leaked: {text}");
        }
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

    /// Regression (step 13 adoption trial): secret names, a signed token,
    /// and a field rule's query parameter reached the journal in clear.
    #[test]
    fn journal_records_lose_secret_names_and_signed_tokens() {
        let redactor = redactor();
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI3In0.c2lnbmF0dXJl";
        // A Node.js name is the request line, with its query.
        let path = "/me?access_token=qs_SECRET_token_abc123&email=bob%40corp.io";
        let begin = json!({"t": "begin", "id": "h1", "name": format!("GET {path}"),
            "parent": null, "input": {"kind": "http", "input": {"method": "GET", "path": path,
            "headers": [["X-Access-Token", "hdr_SECRET_xaccess_999"]],
            "body": {"encoding": "empty"}}}});
        let records = [
            (begin.to_string(), false),
            (
                effect(
                    "database",
                    json!({"sql": "SELECT * FROM users", "params": []}),
                    json!({"ok": {"rows": [{"passwordHash": "$2b$10$hashhash", "id": 1}]}}),
                ),
                false,
            ),
            // The SDKs force a crypto record.
            (
                effect(
                    "crypto",
                    json!({"op": "jwt_sign", "input_digest": "sha256:00",
                        "key_digest": "sha256:01"}),
                    json!({"ok": {"output": token}}),
                ),
                true,
            ),
            (
                effect(
                    "cache",
                    json!({"command": "SET", "args": [format!("jwt:{token}"), "1"]}),
                    json!({"ok": "OK"}),
                ),
                false,
            ),
        ];
        let mut written = String::new();
        for (json, force) in records {
            let out = redactor.journal(json.as_bytes(), force).unwrap();
            assert_eq!(
                redactor.journal(&out, force).unwrap().as_ref(),
                out.as_ref()
            );
            written.push_str(std::str::from_utf8(&out).unwrap());
        }
        for secret in [
            "qs_SECRET_token_abc123",
            "bob%40corp.io",
            "hdr_SECRET_xaccess_999",
            "hashhash",
            token,
        ] {
            assert!(!written.contains(secret), "{secret} leaked: {written}");
        }
        assert!(written.contains(&redactor.mask(token)), "{written}");
    }

    /// A secret with the text of a rule's pattern (the password `password`)
    /// is forgotten at the bound, and the rule's pattern stays.
    #[test]
    fn a_forgotten_secret_leaves_the_rule_patterns() {
        let redactor = redactor();
        let begin = |token: &str| {
            json!({"t": "begin", "id": "h1", "name": "GET /", "parent": null,
                "input": {"kind": "http", "input": {"method": "GET", "path": "/",
                "headers": [["authorization", format!("Bearer {token}")]],
                "body": {"encoding": "empty"}}}})
            .to_string()
        };
        for index in 0..=JOURNAL_SECRETS {
            let token = if index == 0 {
                "password".to_owned()
            } else {
                format!("t-{index:05}")
            };
            redactor.journal(begin(&token).as_bytes(), true);
        }
        assert!(redactor.journal_patterns().contains(&"password".to_owned()));
        let row = effect(
            "database",
            json!({"sql": "SELECT 1", "params": []}),
            json!({"ok": {"rows": [{"password": "hunter2-pw"}]}}),
        );
        let out = redactor.journal(row.as_bytes(), false).unwrap();
        assert!(!std::str::from_utf8(&out).unwrap().contains("hunter2-pw"));
    }

    /// Regression (trial 15) and decision 197: with no forced parse, the
    /// scan finds each CVC name and each card, so a card expiry next to one
    /// is masked in a JSON body, a query, and a form body. An expiry with
    /// no card next to it stays, as a JWT `exp` claim does.
    #[test]
    fn journal_records_lose_card_expiry_and_cvc() {
        let card = "4242424242424242";
        for name in [
            "exp",
            "expiry",
            "exp_month",
            "exp_year",
            "cvc",
            "cvv2",
            "cardExp",
        ] {
            // A new one for each name: a masked CVC is a known secret later.
            let redactor = redactor();
            let begin = |path: String, value: Value| {
                json!({"t": "begin", "id": "h1", "name": "POST /pay", "parent": null,
                    "input": {"kind": "http", "input": {"method": "POST", "path": path,
                    "headers": [], "body": {"encoding": "json", "value": value}}}})
                .to_string()
            };
            let body = json!({"card": {"cvc": "1", name: 2031},
                "pay": {"number": card, name: "12/30"}, "jwt": {name: 1_735_689_600}});
            let form = effect(
                "http",
                json!({"method": "POST", "url": "https://pay.test/v1", "headers": [],
                    "body": {"encoding": "text",
                    "text": format!("card%5Bcvc%5D=1&card%5B{name}%5D=0230")}}),
                json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}}),
            );
            let query = format!("/pay?number={card}&{name}=0130");
            for record in [begin(query, body), form] {
                let out = redactor.journal(record.as_bytes(), false).unwrap();
                let out = std::str::from_utf8(&out).unwrap();
                for clear in ["0130", "12/30", "0230", "2031", card] {
                    assert!(!out.contains(clear), "{name} {clear}: {out}");
                }
                let cvc = name.starts_with("cv");
                assert!(
                    cvc || out.contains("1735689600") || !out.contains("jwt"),
                    "{out}"
                );
            }
            let alone = begin(format!("/x?{name}=0330"), json!({"cache": {name: "0330"}}));
            let out = redactor.journal(alone.as_bytes(), false).unwrap();
            let out = std::str::from_utf8(&out).unwrap();
            assert_eq!(
                out.contains("0330"),
                !name.starts_with("cv"),
                "{name}: {out}"
            );
        }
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
        // The patterns are the rules' patterns, and the environment value
        // with its digest.
        let first = redactor.journal_patterns();
        let rules = self::redactor().journal_patterns();
        assert!(SECRET_HEADERS.len() + 3 < rules.len());
        assert_eq!(first.len(), rules.len() + 2, "{first:?}");
        // No secret has a secret word, which would make every record parse.
        for index in 0..JOURNAL_SECRETS - 1 {
            redactor.journal(begin(&format!("tk-{index:05}")).as_bytes(), true);
        }
        assert!(
            changed(cache("tk-00000")),
            "at the bound every secret is known"
        );
        redactor.journal(begin("tk-extra").as_bytes(), true);
        assert!(
            !changed(cache("tk-00000")),
            "beyond it the oldest request secret goes"
        );
        assert!(changed(cache("tk-00001")) && changed(cache("tk-extra")));
        assert!(changed(cache("env-key-01")), "an environment secret stays");
        let patterns = redactor.journal_patterns();
        assert!(!patterns.contains(&"tk-00000".to_owned()), "{patterns:?}");
        assert!(patterns.contains(&"tk-extra".to_owned()));
    }

    /// The frame of a record names its subject masks, so the index finds a
    /// sealed crash (decision 176). A secret's mask is no subject, and masks
    /// with a key per process name none, as in capture redaction.
    #[test]
    fn journal_subjects_are_the_subject_masks_of_the_record() {
        let rules = reproit_record::config::Redact {
            fields: vec![JsonPath::try_from("$.email".to_owned()).unwrap()],
            ..reproit_record::config::Redact::default()
        };
        let key = super::super::checked_key(&[9; 32]).unwrap();
        let keyed = Redactor::with_key(rules.clone(), key);
        let begin = |email: &str| {
            let body = json!({"email": email, "token": "tk-secret-1", "note": "x"});
            let input = crate::test_support::http_input("POST", "/a", body);
            json!({"t": "begin", "id": "h1", "name": "POST /a", "parent": null, "input": input})
                .to_string()
        };
        let record = begin("carol@corp.io");
        let out = keyed
            .journal(record.as_bytes(), false)
            .unwrap()
            .into_owned();
        let mask = keyed.mask("carol@corp.io");
        let hex = super::super::mask_hex(&mask).unwrap();
        let subjects = keyed.journal_subjects(&out);
        assert_eq!(subjects.iter().map(hex::encode).collect::<Vec<_>>(), [hex]);
        // A known subject replaced with no parse is still named.
        let again = keyed
            .journal(record.as_bytes(), false)
            .unwrap()
            .into_owned();
        assert_eq!(keyed.journal_subjects(&again), subjects);
        assert_eq!(
            keyed.journal_subjects(b"{\"t\":\"end\"}"),
            Vec::<[u8; 16]>::new()
        );
        let process = Redactor::with_key(rules, None);
        let out = process
            .journal(record.as_bytes(), false)
            .unwrap()
            .into_owned();
        assert_eq!(process.journal_subjects(&out), Vec::<[u8; 16]>::new());
    }

    /// Decision 196: an email or phone number that only its shape masks is a
    /// subject in the clear frame too, so `remove --subject` finds a sealed
    /// crash by the email or phone the user types.
    #[test]
    fn journal_subjects_include_shape_masked_emails_and_phone_numbers() {
        let key = super::super::checked_key(&[9; 32]).unwrap();
        let keyed = Redactor::with_key(reproit_record::config::Redact::default(), key);
        let body = json!({"note": "write to Erin@Corp.io or call (212) 555-0199"});
        let input = crate::test_support::http_input("POST", "/a", body);
        let record =
            json!({"t": "begin", "id": "h1", "name": "POST /a", "parent": null, "input": input})
                .to_string();
        let out = keyed
            .journal(record.as_bytes(), false)
            .unwrap()
            .into_owned();
        let text = String::from_utf8_lossy(&out);
        assert!(
            !text.contains("Corp.io") && !text.contains("555-0199"),
            "{text}"
        );
        let mut found: Vec<String> = keyed
            .journal_subjects(&out)
            .iter()
            .map(hex::encode)
            .collect();
        found.sort();
        let typed = ["erin@corp.io", "+1 212 555 0199"].map(|value| keyed.mask(value));
        let mut want = typed.map(|mask| super::super::mask_hex(&mask).unwrap().to_owned());
        want.sort();
        assert_eq!(found, want);
    }
}
