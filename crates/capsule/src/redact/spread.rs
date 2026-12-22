//! The secrets of one capture that are replaced wherever they occur.

use std::collections::{BTreeSet, HashMap};

/// A shorter secret is replaced only where it was found, never inside other text, where a short
/// value such as the cookie `lang=en` would hit unrelated bytes.
const MIN_SPREAD: usize = 8;
/// With more secrets than this, one pass over a text finds those that occur in it. A search for
/// each one takes seconds for a body with thousands of secrets.
const MAX_SEARCHES: usize = 32;

type Head = [u8; MIN_SPREAD];

#[derive(Default)]
pub(super) struct Spread {
    /// Longest first, so that a secret that holds another goes whole.
    secrets: Vec<String>,
    /// The secrets that start with the same bytes, by their place in `secrets`.
    heads: HashMap<Head, Vec<usize>>,
}

impl Spread {
    pub(super) fn new<'a>(found: impl Iterator<Item = &'a String>) -> Self {
        let mut secrets: Vec<String> = found.filter(|s| s.len() >= MIN_SPREAD).cloned().collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut heads: HashMap<Head, Vec<usize>> = HashMap::new();
        for (at, secret) in secrets.iter().enumerate() {
            if let Some(head) = secret.as_bytes().first_chunk() {
                heads.entry(*head).or_default().push(at);
            }
        }
        Self { secrets, heads }
    }

    /// Replaces each secret in `text` with `with(secret)`.
    pub(super) fn apply(&self, text: &mut String, with: impl Fn(&str) -> String) {
        for at in self.occurring(text.as_bytes()) {
            let secret = self.secrets[at].as_str();
            if text.contains(secret) {
                *text = text.replace(secret, &with(secret));
            }
        }
    }

    /// The secrets to look for in `text`, in order.
    fn occurring(&self, text: &[u8]) -> BTreeSet<usize> {
        if self.secrets.len() <= MAX_SEARCHES {
            return (0..self.secrets.len()).collect();
        }
        let mut hits = BTreeSet::new();
        for at in 0..text.len() {
            let Some(head) = text[at..].first_chunk() else { break };
            let same = self.heads.get(head).into_iter().flatten();
            hits.extend(same.filter(|i| text[at..].starts_with(self.secrets[**i].as_bytes())));
        }
        hits
    }
}
