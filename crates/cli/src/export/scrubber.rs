//! The synthetic value for each recorded value. One value has one placeholder in the whole file, so
//! IDs and joins stay consistent, and each placeholder has the type of what it replaces.
//!
//! The rule is an allowlist: a text stays only when it is a short number, a time, a boolean, or a
//! value that the user keeps. Everything else becomes a placeholder.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;

use reproit_engine::{Known, Redactor};

use super::notes::Notes;

/// Names of numbers and dates that identify a person. A number under another name stays exact.
pub const PRIVATE: [&str; 18] = [
    "phone",
    "mobile",
    "fax",
    "birth",
    "born",
    "dob",
    "zip",
    "postal",
    "postcode",
    "passport",
    "iban",
    "accountnumber",
    "routingnumber",
    "taxid",
    "socialsecurity",
    "license",
    "latitude",
    "longitude",
];

/// A text of digits with this length can be a phone or a card number.
const LONG_NUMBER: usize = 7;
const MIN_HEX: usize = 16;
const MAX_NAME: usize = 64;
/// A name with more digits can be an ID or a token.
const MAX_NAME_DIGITS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Text,
    Token,
    Email,
    Uuid,
    Hex,
    Host,
    V4,
    V6,
    Number,
}

/// What the user keeps with `--keep-column` and `--keep-value`.
#[derive(Clone, Debug, Default)]
pub struct Keep {
    pub columns: Vec<String>,
    pub values: Vec<String>,
}

pub struct Scrubber {
    /// The rules of the project, and the `PRIVATE` names.
    pub redactor: Redactor,
    columns: HashSet<String>,
    kept: HashSet<String>,
    /// The first pass reads all values, and its output is dropped.
    pub(super) collecting: bool,
    /// Every text value in lower case. A name that is also a value can be data.
    texts: HashSet<String>,
    /// Column names and the words of SQL, which are no data.
    schema: HashSet<String>,
    /// Long numbers of typed columns with a neutral name, and those with a private name.
    numbers: HashSet<String>,
    private_numbers: HashSet<String>,
    given: HashMap<(Kind, String), String>,
    counts: HashMap<Kind, usize>,
    /// The secrets that a reply holds exact, where other parts hold their placeholders.
    pub known: Known,
    /// What must not be in the file, for the last check.
    replaced: BTreeSet<String>,
    pub notes: Notes,
}

impl Scrubber {
    #[must_use]
    pub fn new(redactor: Redactor, keep: &Keep) -> Self {
        Self {
            redactor,
            columns: keep.columns.iter().map(|name| name.to_lowercase()).collect(),
            kept: keep.values.iter().cloned().collect(),
            collecting: true,
            texts: HashSet::new(),
            schema: HashSet::new(),
            numbers: HashSet::new(),
            private_numbers: HashSet::new(),
            given: HashMap::new(),
            counts: HashMap::new(),
            known: Known::default(),
            replaced: BTreeSet::new(),
            notes: Notes::default(),
        }
    }

    /// Ends the first pass. The numbering starts again, so that the file starts at `str_001`.
    pub fn rewrite(&mut self) {
        self.collecting = false;
        self.given.clear();
        self.counts.clear();
        self.replaced.clear();
        self.notes.restart();
    }

    /// The emails, tokens, and IDs that the second pass replaced.
    #[must_use]
    pub fn replaced(&self) -> &BTreeSet<String> {
        &self.replaced
    }

    #[must_use]
    pub fn keeps_column(&self, name: &str) -> bool {
        self.columns.contains(&name.to_lowercase())
    }

    /// Notes the value of a kept column, which then stays wherever the capture holds it.
    pub fn keep_value(&mut self, name: &str, value: &str) {
        self.note_kept(name, value);
        if self.collecting && !value.is_empty() {
            self.kept.insert(value.to_owned());
        }
    }

    /// True for a value that the user keeps on purpose.
    #[must_use]
    pub fn is_kept(&self, value: &str) -> bool {
        self.kept.contains(value)
    }

    fn keeps(&mut self, name: &str, value: &str) -> bool {
        if self.keeps_column(name) {
            self.keep_value(name, value);
            return true;
        }
        let kept = self.kept.contains(value);
        if kept {
            self.note_kept(name, value);
        }
        kept
    }

    /// True when a value with this name is a secret, or identifies a person.
    #[must_use]
    pub fn is_private(&self, name: &str) -> bool {
        self.redactor.blocks(name) && !self.redactor.counts(name, &serde_json::json!(1))
    }

    /// Notes a name of the schema, which is no data.
    pub fn schema_name(&mut self, name: &str) {
        if self.collecting {
            self.schema.insert(name.to_lowercase());
        }
    }

    #[must_use]
    pub fn is_schema(&self, name: &str) -> bool {
        self.schema.contains(&name.to_lowercase())
    }

    /// `name` when it reads as a name in code, else its placeholder. A name that is also a value,
    /// such as the user name in `{"alice": 3}`, is data.
    pub fn name(&mut self, name: &str) -> String {
        let low = name.to_lowercase();
        // `john.smith` can be a key, and no field name in code has a dot.
        let data = name.contains('.') || self.texts.contains(&low) && !self.schema.contains(&low);
        if name.is_empty() || self.kept.contains(name) || (!data && self.is_name(name)) {
            return name.to_owned();
        }
        self.text("", name)
    }

    /// The type name of an error. With its namespace, such as `System.TimeoutException`, it has
    /// the shape of a host name, and a replay of another type is another failure.
    pub fn error_kind(&mut self, kind: &str) -> String {
        let parts: Vec<&str> = kind.split(['.', '+']).collect();
        let class = parts.last().is_some_and(|p| p.ends_with("Exception") || p.ends_with("Error"));
        // A type name comes from the code: `TypeError`, `app.Work$Failure`, `runtime.errorString`.
        // Another error of another type is another failure, so the file keeps the type.
        let names: Vec<&str> =
            kind.trim_start_matches('*').split(['.', '+', '$']).filter(|p| !p.is_empty()).collect();
        let code = !names.is_empty() && names.iter().all(|part| self.is_name(part));
        let typed = names.last().is_some_and(|p| p.bytes().any(|b| b.is_ascii_uppercase()));
        let dotted = names.len() > 1 && typed;
        // A value of the capture stays a value, whatever its shape.
        if code && (class || dotted) && !self.texts.contains(&kind.to_lowercase()) {
            return kind.to_owned();
        }
        self.name(kind)
    }

    #[must_use]
    pub fn is_name(&self, name: &str) -> bool {
        let mut clean = name.to_owned();
        self.redactor.text(&mut clean);
        // An ID such as `kJhGfDsAqWeRt` has more capitals than the words of a name.
        let capitals = name.bytes().filter(u8::is_ascii_uppercase).count();
        let mixed = capitals > 2 && name.bytes().any(|b| b.is_ascii_lowercase());
        clean == name
            && !(mixed && capitals * 3 > name.len())
            && name.len() <= MAX_NAME
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '$'))
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_$-.[]".contains(&b))
            && name.bytes().filter(u8::is_ascii_digit).count() <= MAX_NAME_DIGITS
    }

    /// True for a lower case word that no value of the capture equals: a part of a route.
    #[must_use]
    pub fn is_route_word(&self, word: &str) -> bool {
        let version = word.strip_prefix('v').is_some_and(|n| is_digits(n) && n.len() < 4);
        let letters = word.starts_with(|c: char| c.is_ascii_lowercase())
            && word.len() <= MAX_NAME
            && word.bytes().all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'-'));
        version || letters && !self.texts.contains(&word.to_lowercase()) && self.is_name(word)
    }

    /// The value for `text`, which the capture holds under `name` (empty: no name).
    pub fn text(&mut self, name: &str, text: &str) -> String {
        let private = self.is_private(name);
        self.value(name, text, private)
    }

    /// Like [`Self::text`], where the caller knows if the value is private.
    pub fn value(&mut self, name: &str, text: &str, private: bool) -> String {
        let new = self.synthetic(name, text, private);
        if new != text {
            self.note_replaced(name, &new);
        }
        new
    }

    fn synthetic(&mut self, name: &str, text: &str, private: bool) -> String {
        if text.trim().is_empty() || self.keeps(name, text) {
            return text.to_owned();
        }
        let recorded = self.recorded(text);
        let text = recorded.as_str();
        if is_placeholder(text) {
            return text.to_owned();
        }
        if self.collecting {
            self.texts.insert(text.to_lowercase());
        }
        if let Some(number) = self.number(text, private, false) {
            return number;
        }
        if is_moment(text) {
            return if private { format!("2000-01-01{}", &text[10..]) } else { text.to_owned() };
        }
        if !private && matches!(text, "true" | "false" | "null") {
            return text.to_owned();
        }
        self.shaped(name, text, private)
    }

    fn shaped(&mut self, name: &str, text: &str, private: bool) -> String {
        let hex = text.strip_prefix("0x").unwrap_or(text);
        if is_uuid(text) {
            return self.give(Kind::Uuid, &text.to_lowercase());
        }
        if is_email(text) {
            return self.give(Kind::Email, &text.to_lowercase());
        }
        if let Ok(ip) = text.parse::<IpAddr>() {
            return self.give(if ip.is_ipv4() { Kind::V4 } else { Kind::V6 }, text);
        }
        if let Some(json) = self.json(name, text) {
            return json;
        }
        if hex.len() >= MIN_HEX && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let start = &text[..text.len() - hex.len()];
            return start.to_owned() + &self.give(Kind::Hex, &hex.to_lowercase());
        }
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        let phone = text.chars().all(|c| c.is_ascii_digit() || "+-(). ".contains(c));
        if phone && digits.len() >= LONG_NUMBER {
            // One form for each way to write the number, so that the matcher knows it.
            return format!("+{}", self.fake_digits(&digits));
        }
        let mut masked = text.to_owned();
        self.redactor.text(&mut masked);
        if private || masked != text {
            return self.give(Kind::Token, text);
        }
        if text.contains(char::is_whitespace) {
            return self.give(Kind::Text, text);
        }
        if text.contains("://") {
            return self.url(text);
        }
        if is_host(text) {
            return self.give(Kind::Host, &text.to_lowercase());
        }
        if text.starts_with('/') {
            return "/".to_owned() + &self.give(Kind::Text, text);
        }
        if text.contains(':') && !text.contains('\\') {
            let parts: Vec<String> = text.split(':').map(|part| self.text("", part)).collect();
            return parts.join(":");
        }
        self.give(Kind::Text, text)
    }

    /// A placeholder for a value that no driver reads as its type, such as an argument of a call.
    pub fn opaque(&mut self, text: &str) -> String {
        if self.kept.contains(text) {
            return text.to_owned();
        }
        let recorded = self.recorded(text);
        let text = recorded.as_str();
        if is_placeholder(text) {
            return text.to_owned();
        }
        self.give(Kind::Text, text)
    }

    /// `text` as record time wrote it in the request and the response, so that one value gets one
    /// placeholder in the file.
    fn recorded(&self, text: &str) -> String {
        let mut text = text.to_owned();
        self.known.text(&mut text);
        text
    }

    pub fn host(&mut self, host: &str) -> String {
        if self.kept.contains(host) {
            return host.to_owned();
        }
        self.give(Kind::Host, &host.to_lowercase())
    }

    pub fn token(&mut self, text: &str) -> String {
        if self.kept.contains(text) || is_placeholder(text) {
            return text.to_owned();
        }
        self.give(Kind::Token, text)
    }

    /// The value of a number: `typed` in a number column or as a JSON number. `None` when `text` is
    /// no plain number.
    pub fn number(&mut self, text: &str, private: bool, typed: bool) -> Option<String> {
        let body = text.strip_prefix('-').unwrap_or(text);
        let sign = &text[..text.len() - body.len()];
        if self.kept.contains(text) {
            return Some(text.to_owned());
        }
        // `1.5e9`, which JSON and a float column can hold.
        if body.starts_with(|c: char| c.is_ascii_digit())
            && body.contains(['e', 'E'])
            && body.parse::<f64>().is_ok()
        {
            return if private { Some("1".to_owned()) } else { typed.then(|| text.to_owned()) };
        }
        if let Some((int, fraction)) = body.split_once('.') {
            if !is_digits(int) || !is_digits(fraction) {
                return None;
            }
            let short = int.len() + fraction.len() < LONG_NUMBER;
            return Some(match private {
                true => format!("1.{}", "0".repeat(fraction.len())),
                false if typed || short => text.to_owned(),
                false => {
                    format!("{}.{}", self.number(int, false, false)?, "0".repeat(fraction.len()))
                }
            });
        }
        if !is_digits(body) {
            return None;
        }
        let long = body.len() >= LONG_NUMBER;
        if self.collecting && typed && (long || private) {
            let list = if private { &mut self.private_numbers } else { &mut self.numbers };
            list.insert(body.to_owned());
        }
        let known = long && self.private_numbers.contains(body);
        let stays = !long || typed || self.numbers.contains(body);
        if !private && !known && stays {
            return Some(text.to_owned());
        }
        Some(sign.to_owned() + &self.fake_digits(body))
    }

    /// Other digits with the same length, on the same side of the limits of the integer types.
    fn fake_digits(&mut self, digits: &str) -> String {
        self.give(Kind::Number, digits)
    }

    fn give(&mut self, kind: Kind, value: &str) -> String {
        if !self.collecting && !matches!(kind, Kind::Text | Kind::Host | Kind::Number) {
            self.replaced.insert(value.to_owned());
        }
        let key = (kind, value.to_owned());
        if let Some(given) = self.given.get(&key) {
            return given.clone();
        }
        let count = self.counts.entry(kind).or_default();
        *count += 1;
        let n = *count;
        let made = match kind {
            Kind::Text => format!("str_{n:03}"),
            Kind::Token => format!("tok_{n:016x}"),
            Kind::Email => format!("user_{n}@example.invalid"),
            // The version digit stays, because an app can check it.
            Kind::Uuid => format!("00000000-0000-{}000-8000-{n:012x}", &value[14..15]),
            Kind::Hex => format!("{n:0width$x}", width = value.len()),
            Kind::Host => format!("host-{n}.example.invalid"),
            Kind::V4 => {
                let net = ["192.0.2", "198.51.100", "203.0.113"][n / 250 % 3];
                format!("{net}.{}", n % 250 + 1)
            }
            Kind::V6 => format!("2001:db8::{:x}", n % 0xFFFF + 1),
            Kind::Number => digits_like(value, n),
        };
        self.given.insert(key, made.clone());
        made
    }
}

/// How many limits of the integer types `digits` is over.
fn limits(digits: &str) -> usize {
    const LIMITS: [u128; 5] =
        [i32::MAX as u128, u32::MAX as u128, 1 << 53, i64::MAX as u128, u64::MAX as u128];
    let value = digits.parse().unwrap_or(u128::MAX);
    LIMITS.iter().filter(|limit| value > **limit).count()
}

/// `n` as a number with the length of `digits`. The start picks the side of each limit.
fn digits_like(digits: &str, n: usize) -> String {
    let make = |start: &str| {
        let width = digits.len().saturating_sub(start.len());
        let count = n.to_string();
        let count = &count[count.len().saturating_sub(width)..];
        format!("{start}{count:0>width$}")
    };
    let all = ["1", "3", "93"].map(make);
    let same = all.iter().find(|made| limits(made) == limits(digits));
    same.unwrap_or(&all[0]).clone()
}

pub fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// True when all of `text` is a placeholder, also one of record time.
fn is_placeholder(text: &str) -> bool {
    text == "[REDACTED]" || (!is_digits(text) && reproit_engine::is_placeholder(text))
}

/// A date, or a date and a time: `2026-01-05`, `2026-01-05T10:00:00.25Z`.
fn is_moment(text: &str) -> bool {
    let shape = |text: &str, shape: &str| {
        text.len() == shape.len()
            && text.bytes().zip(shape.bytes()).all(|(b, s)| match s {
                b'0' => b.is_ascii_digit(),
                s => b == s,
            })
    };
    let (Some(date), Some(rest)) = (text.get(..10), text.get(10..)) else { return false };
    let time = rest.get(..6).is_some_and(|t| shape(t, "T00:00") || shape(t, " 00:00"));
    let end = rest.get(6..).unwrap_or_default();
    let zone = end.bytes().all(|b| b.is_ascii_digit() || b":.+-Z".contains(&b));
    shape(date, "0000-00-00") && (rest.is_empty() || time && zone && end.len() <= 19)
}

pub fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn is_email(text: &str) -> bool {
    let clean =
        !text.contains(|c: char| c.is_whitespace() || c.is_control() || "<>\"':/".contains(c));
    let parts = text.split_once('@').filter(|(user, _)| clean && !user.is_empty());
    parts.is_some_and(|(_, domain)| domain.contains('.') && !domain.contains('@'))
}

fn is_host(text: &str) -> bool {
    let label = |label: &str| {
        !label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let last = text.rsplit('.').next().unwrap_or_default();
    text.contains('.')
        && text.split('.').all(label)
        && last.bytes().all(|b| b.is_ascii_alphabetic())
}
