//! The secrets of one capture that are replaced wherever they occur.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::MASK;
use super::placeholder::{PLACEHOLDER_LEN, has_placeholder};

/// A shorter secret is replaced only where it was found, never inside other text, where a short
/// value such as the cookie `lang=en` would hit unrelated bytes.
pub(super) const MIN_SPREAD: usize = 8;
/// With more secrets than this, one pass over a text replaces those that occur in it. A search for
/// each one takes seconds for a body with thousands of secrets.
const MAX_SEARCHES: usize = 32;

type Head = [u8; MIN_SPREAD];

#[derive(Default)]
pub(super) struct Spread {
    /// Longest first, so that a secret that holds another goes whole.
    secrets: Vec<String>,
    /// The lengths of the secrets that start with the same bytes, longest first. Thousands of
    /// secrets can have the same start, but they have few lengths.
    heads: HashMap<Head, BTreeSet<Reverse<usize>>>,
    all: HashSet<String>,
}

/// A shorter secret is masked only as a whole word. Inside other words it is most often chance.
const MIN_INSIDE: usize = 4;

/// Masks the secrets that are too short to spread in a text that leaves the sealed bytes. They get
/// one fixed mask, because the hash of an assert reason must not change with the key of a capture.
pub(super) fn mask_short(found: &BTreeSet<String>, text: &mut String) {
    let lengths: BTreeSet<usize> =
        found.iter().map(String::len).filter(|len| (1..MIN_SPREAD).contains(len)).collect();
    let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let (mut out, mut at) = (String::new(), 0);
    while let Some(first) = text[at..].chars().next() {
        // The hex digits of a placeholder can hold a short number by chance.
        if has_placeholder(text.get(at..at + PLACEHOLDER_LEN).unwrap_or_default()) {
            out.push_str(&text[at..at + PLACEHOLDER_LEN]);
            at += PLACEHOLDER_LEN;
            continue;
        }
        let hit = lengths.iter().rev().map(|len| at + len).find(|end| {
            text.get(at..*end).is_some_and(|word| {
                let joined = |inner: Option<char>, outer| is_word(inner) && is_word(outer);
                let whole = !joined(Some(first), text[..at].chars().next_back())
                    && !joined(word.chars().next_back(), text[*end..].chars().next());
                (whole || word.len() >= MIN_INSIDE) && found.contains(word)
            })
        });
        out.push_str(if hit.is_some() { MASK } else { &text[at..at + first.len_utf8()] });
        at = hit.unwrap_or(at + first.len_utf8());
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
        Self { secrets, heads, all }
    }

    pub(super) fn has(&self, text: &str) -> bool {
        self.all.contains(text)
    }

    /// Replaces each secret in `text` with `with(secret)`.
    pub(super) fn apply(&self, text: &mut String, with: impl Fn(&str) -> String) {
        if self.secrets.len() > MAX_SEARCHES {
            return self.scan(text, with);
        }
        for secret in &self.secrets {
            if text.contains(secret) {
                *text = text.replace(secret, &with(secret));
            }
        }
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
