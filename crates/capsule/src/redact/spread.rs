//! The secrets of one capture that are replaced wherever they occur.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::MASK;
use super::placeholder::PLACEHOLDERS;
use super::placeholder::{PLACEHOLDER_LEN, has_placeholder};

/// A shorter secret is replaced only where it was found, never inside other text, where a short
/// value such as the cookie `lang=en` would hit unrelated bytes.
pub(super) const MIN_SPREAD: usize = 8;
/// With more secrets than this, one pass over a text replaces those that occur in it. A search for
/// each one takes seconds for a body with thousands of secrets.
const MAX_SEARCHES: usize = 32;

type Head = [u8; MIN_SPREAD];

#[derive(Clone, Debug, Default)]
pub(super) struct Spread {
    /// Longest first, so that a secret that holds another goes whole.
    secrets: Vec<String>,
    /// The lengths of the secrets that start with the same bytes, longest first. Thousands of
    /// secrets can have the same start, but they have few lengths.
    heads: HashMap<Head, BTreeSet<Reverse<usize>>>,
    all: HashSet<String>,
    /// Secrets under [`MIN_SPREAD`]. Only a comparison that treats both sides alike looks for them.
    short: BTreeSet<String>,
}

/// A shorter secret is masked only as a whole word. Inside other words it is most often chance.
const MIN_INSIDE: usize = 4;

/// Masks the secrets that are too short to spread in a text that leaves the sealed bytes. They get
/// one fixed mask, because the hash of an assert reason must not change with the key of a capture.
pub(super) fn mask_short(found: &BTreeSet<String>, text: &mut String) {
    let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    replace_short(
        found,
        text,
        |_| MASK.to_owned(),
        |before, word, after| {
            let joined = |inner: Option<char>, outer| is_word(inner) && is_word(outer);
            let whole = !joined(word.chars().next(), before.chars().next_back())
                && !joined(word.chars().next_back(), after.chars().next());
            whole || word.len() >= MIN_INSIDE
        },
    );
}

/// Replaces each short secret of `found` for which `accepts(text before, secret, text after)`. The
/// longest one at a place counts, and a placeholder stays whole.
pub(super) fn replace_short(
    found: &BTreeSet<String>,
    text: &mut String,
    with: impl Fn(&str) -> String,
    accepts: impl Fn(&str, &str, &str) -> bool,
) {
    let lengths: BTreeSet<usize> =
        found.iter().map(String::len).filter(|len| (1..MIN_SPREAD).contains(len)).collect();
    if lengths.is_empty() {
        return;
    }
    let (mut out, mut at) = (String::new(), 0);
    while let Some(first) = text[at..].chars().next() {
        // The hex digits of a placeholder can hold a short number by chance.
        if has_placeholder(text.get(at..at + PLACEHOLDER_LEN).unwrap_or_default()) {
            out.push_str(&text[at..at + PLACEHOLDER_LEN]);
            at += PLACEHOLDER_LEN;
            continue;
        }
        let hit = lengths.iter().rev().filter_map(|len| text.get(at..at + len)).find(|word| {
            found.contains(*word) && accepts(&text[..at], word, &text[at + word.len()..])
        });
        if let Some(word) = hit {
            out.push_str(&with(word));
            at += word.len();
        } else {
            out.push(first);
            at += first.len_utf8();
        }
    }
    *text = out;
}

impl Spread {
    pub(super) fn new<'a>(found: impl Iterator<Item = &'a String>) -> Self {
        let mut secrets: Vec<String> = found.filter(|s| s.len() >= MIN_SPREAD).cloned().collect();
        secrets.sort_by_key(|s| Reverse(s.len()));
        let mut heads: HashMap<Head, BTreeSet<Reverse<usize>>> = HashMap::new();
        for secret in &secrets {
            if let Some(head) = secret.as_bytes().first_chunk() {
                heads.entry(*head).or_default().insert(Reverse(secret.len()));
            }
        }
        let all = secrets.iter().cloned().collect();
        Self { secrets, heads, all, short: BTreeSet::new() }
    }

    /// Like [`Self::new`], and `apply` replaces the short ones too.
    pub(super) fn every<'a>(found: impl Iterator<Item = &'a String> + Clone) -> Self {
        let short = found.clone().filter(|s| (1..MIN_SPREAD).contains(&s.len())).cloned();
        Self { short: short.collect(), ..Self::new(found) }
    }

    /// The secrets that `text` holds. The hex of a placeholder can look like a short one.
    /// JSON of a writer that escapes more than it must, such as `\\u002f`, is searched decoded too.
    pub(super) fn hits(&self, text: &str, out: &mut BTreeSet<String>) {
        let text = PLACEHOLDERS.replace_all(text, "\0");
        self.search(&text, out);
        if text.contains('\\') {
            self.search(&unescaped(&text), out);
        }
    }

    fn search(&self, text: &str, out: &mut BTreeSet<String>) {
        for at in 0..text.len() {
            let head = text.as_bytes()[at..].first_chunk();
            let lengths = head.and_then(|head| self.heads.get(head)).into_iter().flatten();
            let long = lengths.filter_map(|len| text.get(at..at + len.0));
            out.extend(long.filter(|part| self.all.contains(*part)).map(str::to_owned));
        }
        out.extend(self.short.iter().filter(|secret| text.contains(*secret)).cloned());
    }

    pub(super) fn has(&self, text: &str) -> bool {
        self.all.contains(text) || self.short.contains(text)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.all.is_empty() && self.short.is_empty()
    }

    /// Replaces each secret in `text` with `with(secret)`.
    pub(super) fn apply(&self, text: &mut String, with: impl Fn(&str) -> String) {
        if self.secrets.len() > MAX_SEARCHES {
            self.scan(text, &with);
        } else {
            for secret in &self.secrets {
                if text.contains(secret) {
                    *text = text.replace(secret, &with(secret));
                }
            }
        }
        replace_short(&self.short, text, with, |_, _, _| true);
    }

    fn scan(&self, text: &mut String, with: impl Fn(&str) -> String) {
        let (mut out, mut copied, mut at) = (String::new(), 0, 0);
        while let Some(head) = text.as_bytes()[at..].first_chunk() {
            let lengths = self.heads.get(head).into_iter().flatten();
            let mut here = lengths.filter_map(|len| text.get(at..at + len.0));
            let Some(secret) = here.find(|part| self.all.contains(*part)) else {
                at += 1;
                continue;
            };
            out.push_str(&text[copied..at]);
            out.push_str(&with(secret));
            at += secret.len();
            copied = at;
        }
        if copied > 0 {
            out.push_str(&text[copied..]);
            *text = out;
        }
    }
}

/// `text` without the escapes that JSON allows but does not need.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let code = rest.strip_prefix("\\u").and_then(|hex| hex.get(..4));
        let decoded = code.and_then(|hex| char::from_u32(u32::from_str_radix(hex, 16).ok()?));
        let len = match (rest.as_bytes().get(1), decoded) {
            (Some(b'u'), Some(c)) => {
                out.push(c);
                6
            }
            (Some(b'/'), _) => {
                out.push('/');
                2
            }
            // The byte after a backslash starts no escape of its own.
            (Some(b'\\'), _) => {
                out.push_str("\\\\");
                2
            }
            _ => {
                out.push('\\');
                1
            }
        };
        rest = &rest[len..];
    }
    out + rest
}
