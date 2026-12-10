//! Each crash journal record is redacted before it is written, with the masks of capture redaction.
//! Records come in causal order, so a secret is known before a later record holds it. One scan
//! finds known secrets, their digests, rule keys, and secret header names. Hits on known secrets
//! only are replaced in the bytes. Any other hit parses the record.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use reproit_record::config::{JsonPath, Redact};
use reproit_record::effect::{
    PERSON_ENDS, PERSON_FIELDS, PERSON_TABLES, PERSON_WORDS, SECRET_HEADERS, SECRET_WORDS,
};
use reproit_record::limits::JOURNAL_SECRETS;
use reproit_record::{Call, System, digest};
use serde_json::Value;

use super::mask::{MASK_HEX_CHARS, MASK_PREFIX};
use super::scrub::{MIN_SCRUB_CHARS, input_parts, replace_all};
use super::{Redactor, Secrets, each_text, header_secrets, is_masked, pii, scrub_value, shape};
use crate::journal::{Record, SUBJECT_BYTES, input_of};

impl Redactor {
    /// Redacts one journal record (JSON): `Borrowed` when it needs no change,
    /// `None` when it cannot be redacted and must not be written. `force` parses
    /// a record that can hold a secret no scan knows yet (an environment read).
    pub fn journal<'a>(&self, json: &'a [u8], force: bool) -> Option<Cow<'a, [u8]>> {
        let journaled = self.journaled.read().ok()?;
        let (hits, people) = journaled.scan(json);
        // Personal data has no fixed pattern to substitute: only a parse finds
        // it, unless each piece is a known secret that a hit covers.
        let unknown_pii = || pii::has_any(json) && !journaled.known_pii(json, &hits);
        let parse = force || people || journaled.unscannable(json) || unknown_pii();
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
        let masks = memchr::memmem::find_iter(redacted, MASK_PREFIX.as_bytes()).filter_map(|at| {
            let start = at + MASK_PREFIX.len();
            subject_bytes(redacted.get(start..start + MASK_HEX_CHARS)?)
        });
        // Most records hold no mask, and those need no lock.
        let mut masks = masks.filter(|_| self.key_id.is_some()).peekable();
        let Some(journaled) = masks.peek().and_then(|_| self.journaled.read().ok()) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let new = |m: &[u8; SUBJECT_BYTES]| journaled.subjects.contains(m) && seen.insert(*m);
        masks.filter(new).collect()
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
            Record::Pending { call, .. } | Record::Settled { call, .. } => {
                self.mask_effect(call, &mut Value::Null, &mut secrets);
                self.pii_effect(call, &Value::Null, &mut secrets);
            }
            _ => {
                let value: Value = serde_json::from_slice(json).ok()?;
                let fields = value.as_object().into_iter().flatten();
                let fields = fields.filter(|(key, _)| !is_recorder_key(key));
                fields.for_each(|(_, text)| self.pii_json(text, &mut secrets));
                other = Some(value);
            }
        }
        self.journaled.write().ok()?.learn(self, &secrets, from_env);
        let scrub = secrets.into_scrub(self);
        match &mut record {
            Record::Begin { input, name, .. } | Record::Input { input, name, .. } => {
                // A Node.js name is the request line, with its query.
                *name = replace_all(name, &scrub.everywhere);
                let mut parsed = parsed?;
                scrub.input(&mut parsed);
                *input = serde_json::to_value(parsed).ok()?;
            }
            Record::Effect { call, result, .. } => scrub.effect(call, result),
            Record::Pending { call, .. } | Record::Settled { call, .. } => {
                scrub.effect(call, &mut Value::Null);
            }
            // An end, fatal, or incomplete record: its error text can hold a
            // secret that a request carried.
            _ => {
                let mut value = other?;
                let fields = value.as_object_mut().into_iter().flatten();
                let fields = fields.filter(|(key, _)| !is_recorder_key(key));
                fields.for_each(|(_, text)| scrub_value(text, &scrub.everywhere));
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

/// The secrets this process knows, at most `JOURNAL_SECRETS`. When full, the oldest request secret
/// goes first. Environment secrets go last: the app reads them once and keeps them for life.
#[derive(Default)]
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
            let columns = ["", " ", "(", ","].map(|p| (format!("{p}{name}"), Found::Column));
            let queries = ['?', '&'].map(|prefix| (format!("{prefix}{name}="), Found::Name));
            (columns.into_iter().chain(queries)).for_each(|(p, found)| patterns.insert(p, found));
        }
        let headers = rules.headers.iter().map(String::as_str);
        let headers = SECRET_HEADERS.iter().copied().chain(headers);
        headers.for_each(|name| patterns.insert(json_text(name), Found::Header));
        // Each word with `_`, `-`, `.`, or nothing between its parts, as
        // `is_secret_name` reads it. `session` and `sid` are secret only as a
        // whole name, or each `session:<id>` cache key would make a parse.
        let forms_of = |w: &&str| ["_", "-", ".", ""].map(|by| w.replace('_', by));
        let forms = SECRET_WORDS.iter().flat_map(forms_of);
        for word in forms.chain(["\"session\"", "session=", "\"sid\"", "sid="].map(String::from)) {
            if word.len() >= 4 {
                patterns.insert(word, Found::Name);
                continue;
            }
            // `cvv` and `cvc` are short: as a key's start or end, a query name,
            // or in brackets (`card[cvc]`, `card%5Bcvc%5D`). A card expiry needs no
            // pattern: it is secret only beside a CVC, a card number, or a card.
            for (start, end) in [("\"", ""), ("", "\""), ("", "="), ("[", ""), ("5B", "")] {
                patterns.insert(format!("{start}{word}{end}"), Found::Name);
            }
        }
        // A bare name is a person's only in some places (decision 234, `scan`).
        let display = ["_", "-", ".", ""].map(|by| (format!("display{by}name"), true));
        let words = person_words().map(|word| (word, false)).chain(display);
        for (word, bare) in words.chain([("name".to_owned(), true)]) {
            let found = || if bare { Found::Bare } else { Found::Name };
            if word.len() >= 4 && word != "name" {
                patterns.insert(word, found());
                continue;
            }
            // `zip`, `dob`, and `name` as a key's start, a query name, or an
            // SQL column. Not `zip"`, which every `gzip` header value holds.
            for affix in ["\"%", "?%=", "&%=", "(%", ",%", " %", "`%"] {
                patterns.insert(affix.replace('%', &word), found());
            }
        }
        Journaled {
            patterns,
            blind_fields: rules.fields.iter().any(|path| path.last_field().is_none()),
            ..Journaled::default()
        }
    }

    pub(super) fn mask_known(&self, value: &mut Value) {
        let known = |text: &str| self.secrets.get(text).map(|known| known.mask.clone());
        each_text(value, &mut |text| _ = known(text).map(|mask| *text = mask));
    }

    /// For a line of the app's log (decision 257): true when a rule name or
    /// a person's bare name hits, and each known secret in it with its mask.
    pub(super) fn log_scan(&self, bytes: &[u8]) -> (bool, Vec<(String, String)>) {
        let (hits, mut rule) = self.scan(bytes);
        let mut known = Vec::new();
        for (_, _, found) in hits {
            match found {
                Found::Secret(text) if text.chars().count() >= MIN_SCRUB_CHARS => {
                    known.extend((self.secrets.get(text)).map(|k| (text.clone(), k.mask.clone())));
                }
                Found::Secret(_) => {}
                _ => rule = true,
            }
        }
        (rule, known)
    }

    /// Only a parse can redact the record: a Node.js body (raw base64) whose bytes hold a pattern
    /// or an escape, or an HTTP body when a field rule has no key to find.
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
        let (hits, people) = self.scan(&body);
        people || !hits.is_empty() || memchr::memchr(b'\\', &body).is_some() || pii::has_any(&body)
    }

    /// True when each piece of personal data in `json` is a known secret that a
    /// hit covers outside SQL text, so `substitute` masks it as a parse would:
    /// a body's `$.email` in later records of its request (decision 246).
    fn known_pii(&self, json: &[u8], hits: &[Hit<'_>]) -> bool {
        let Ok(text) = std::str::from_utf8(json) else {
            return false;
        };
        let sql = string_span(json, br#""sql":"#);
        let in_sql = |at| sql.is_some_and(|(start, end)| (start..end).contains(&at));
        let known = |text: &String| self.secrets.get(text).is_some_and(|k| !k.env_only);
        let covered = |span: &std::ops::Range<usize>| {
            let spans = |&(at, p, _): &Hit<'_>| at == span.start && p.len() == span.len();
            hits.iter()
                .any(|hit| spans(hit) && matches!(hit.2, Found::Secret(t) if known(t)))
        };
        let found = pii::find(text);
        let substituted = |f: &pii::Found| !in_sql(f.span.start) && covered(&f.span);
        !pii::url_coded(json) && !found.is_empty() && found.iter().all(substituted)
    }

    /// The rule hits in `bytes`, and true when a bare name there can be a
    /// person's (decision 234): next to an email or phone word, or in SQL
    /// text that names a table of people. Only a parse can tell.
    fn scan<'p>(&'p self, bytes: &[u8]) -> (Vec<Hit<'p>>, bool) {
        let (mut hits, mut bare, own) = (Vec::new(), false, own_name_at(bytes));
        self.patterns.search(bytes, |hit| match hit.2 {
            Found::Bare => bare |= Some(hit.0) != own,
            _ => hits.push(hit),
        });
        let near = || on_person_table(bytes) || holds_word(bytes, &["email", "phone"]);
        (hits, bare && near())
    }

    /// The record with each known secret replaced by its mask, as a parse would
    /// give it, or `None` when only a parse can tell: a rule finds a value that
    /// is not a known secret, or a clock or random effect, which never changes.
    fn substitute<'a>(&self, json: &'a [u8], hits: &[Hit<'_>]) -> Option<Cow<'a, [u8]>> {
        let has = |kind: &[u8]| memchr::memmem::find(json, kind).is_some();
        let call = holds_call(json);
        if call && (has(br#""kind":"clock""#) || has(br#""kind":"random""#)) {
            return None;
        }
        // Capture redaction never masks SQL text (an environment value can
        // also be a table name), so the journal does not either.
        let database = call && has(br#""kind":"database""#);
        let sql = database.then(|| string_span(json, br#""sql":"#)).flatten();
        let in_sql = |at| sql.is_some_and(|(start, end)| (start..end).contains(&at));
        let usable = |known: &Known| call || !known.env_only;
        let known = |text: &String| {
            let long = text.chars().count() >= MIN_SCRUB_CHARS;
            is_masked(text) || (long && self.secrets.get(text).is_some_and(usable))
        };
        // A rule name in the recorder's own parts needs no parse. A known
        // secret there is still replaced.
        let rules_hit = hits.iter().any(|hit| !matches!(hit.2, Found::Secret(_)));
        let recorder = rules_hit.then(|| shape::recorder_parts(json, database));
        let parts = recorder.unwrap_or_default();
        let held = |at, len| parts.iter().any(|p| p.contains(&at) && at + len <= p.end);
        let mut spans = Vec::new();
        for &(at, pattern, found) in hits {
            let rest = &json[at + pattern.len()..];
            let secrets = match found {
                Found::Secret(_) if in_sql(at) => continue,
                // An environment value outside a call stays, here and in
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
                // A secret name as an object key: its string value is at a
                // known place, so a known secret there is masked as a parse
                // masks it. Any other place of a name needs the parse.
                Found::Name => vec![key_value(json, at, at + pattern.len())?.to_owned()],
                Found::Bare => return None,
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
        let keyed = redactor.key_id.is_some();
        let subjects = secrets.subjects.iter().filter(|_| keyed);
        for subject in subjects.filter_map(|hex| subject_bytes(hex.as_bytes())) {
            if self.subjects.insert(subject) {
                self.subject_order.push_back(subject);
            }
            if self.subject_order.len() > JOURNAL_SECRETS
                && let Some(old) = self.subject_order.pop_front()
            {
                self.subjects.remove(&old);
            }
        }
        // An alias has its own mask, the value's mask in the alias's encoding.
        // It goes first, because a rule can also add the alias as a value.
        for (alias, mask) in &secrets.aliases {
            self.add(alias, || mask.clone(), false, from_env);
        }
        for (set, env_only) in [(&secrets.everywhere, false), (&secrets.env, true)] {
            for text in set {
                self.add(text, || redactor.mask(text), env_only, from_env || env_only);
            }
        }
    }

    /// `mask` runs only for a new secret: an HMAC per record is most of
    /// the cost of a small record.
    fn add(&mut self, text: &str, mask: impl FnOnce() -> String, env_only: bool, from_env: bool) {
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
            patterns_of(&old).for_each(|p| self.patterns.remove(&p));
        }
        let secret = |pattern| (pattern, Found::Secret(text.to_owned()));
        (patterns_of(text).map(secret)).for_each(|(p, found)| self.patterns.insert(p, found));
        self.order.push_back((text.to_owned(), from_env));
        let mask = mask();
        (self.secrets).insert(text.to_owned(), Known { env_only, mask });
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

/// True when `json` is an effect, pending, or settled record. The parse redacts the call of each
/// as an effect (`rewrite`), so `substitute` must too. It read only an effect so, and a pending
/// INSERT kept the parameter of a rule column in clear (decision 347). Outside a string these
/// bytes can only be the record kind. A kind inside a row only makes more text masked.
fn holds_call(json: &[u8]) -> bool {
    let tags = [
        &br#""t":"effect""#[..],
        br#""t":"pending""#,
        br#""t":"settled""#,
    ];
    tags.iter()
        .any(|tag| memchr::memmem::find(json, tag).is_some())
}

/// True when the SQL text in `bytes` names a table of people as the parse reads it, in either SQL
/// reading (decision 243). Text that does not decode counts when it holds a table word.
fn on_person_table(bytes: &[u8]) -> bool {
    let Some((at, end)) = string_span(bytes, br#""sql":"#) else {
        return false;
    };
    let Ok(sql) = serde_json::from_slice::<String>(&bytes[at - 1..=end]) else {
        return holds_word(&bytes[at..end], PERSON_TABLES);
    };
    let reads = |system| super::sql::on_person_table(system, &sql);
    reads(System::Postgres) || reads(System::Mysql)
}

/// True when `text` holds a word of `words` (lower case) in any case. Not a
/// scan pattern: a secret with the same text would lose its pattern.
pub(super) fn holds_word(text: &[u8], words: &[&str]) -> bool {
    let at =
        |w: &[u8], i: usize| (text[i..].get(..w.len())).is_some_and(|t| t.eq_ignore_ascii_case(w));
    let found = |w: &[u8]| memchr::memchr2_iter(w[0], w[0] & !0x20, text).any(|i| at(w, i));
    words.iter().any(|word| found(word.as_bytes()))
}

/// Where the record's own `name` key is, when it follows `t` and `id` as both
/// SDKs write it. It is no bare name.
fn own_name_at(json: &[u8]) -> Option<usize> {
    let starts = [&br#"{"t":"begin","id":"#[..], br#"{"t":"input","id":"#];
    let id = starts.iter().find(|start| json.starts_with(start))?.len();
    let end = shape::string_end(json, id)?;
    json[end..].starts_with(br#","name":"#).then_some(end + 1)
}

/// The recorder's own fields of an end, fatal, or incomplete record. An
/// `at_us` of 13 digits can pass the Luhn check, and a mask would break the
/// record. Every other field (the error, the reason, any new field) is read.
fn is_recorder_key(key: &str) -> bool {
    matches!(key, "t" | "id" | "status" | "at_us")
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

/// The string value of the object key that holds the bytes `at..end`, when the key and the value
/// have no escapes. A record is compact JSON, so an unescaped quote after `{` or `,` starts a key
/// or an array item, and only a key has a colon after its closing quote.
fn key_value(json: &[u8], at: usize, end: usize) -> Option<&str> {
    let open = memchr::memrchr(b'"', json.get(..=at)?)?;
    let before = *json.get(open.checked_sub(1)?)?;
    let close = open + 1 + memchr::memchr2(b'"', b'\\', json.get(open + 1..)?)?;
    let key_holds_hit = json[close] == b'"' && end <= close + 1;
    let value = json.get(close + 1..)?.strip_prefix(b":")?;
    (matches!(before, b'{' | b',') && key_holds_hit).then(|| simple_string(value))?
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
    /// A bare name, which is a person's only in some places (`scan`). It is
    /// not a hit.
    Bare,
    /// A known secret or its digest.
    Secret(String),
}

/// Where a pattern starts, the pattern, and what it found.
type Hit<'p> = (usize, &'p str, &'p Found);

const HASH_BITS: u32 = 18;

/// Finds many patterns in one pass: a rolling hash of the last four bytes selects the few patterns
/// to compare. A pattern's anchor is the four bytes that the fewest other patterns share: all
/// digests start `sha256:`, and one bucket of thousands of secrets made scans slow (decision 209).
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
mod tests;
