//! Finds secrets in free text with the rules of `patterns.json`. Cloud has a copy of this file and
//! of the rules, and its CI compares them.
//!
//! 1. [`View`] is the text with its escapes decoded, and a map from each place back to the text.
//! 2. Each [`Rule`] runs over the view, and the map gives the bytes of the secret in the text.

use std::borrow::Cow;
use std::ops::Range;

use regex::Regex;
use serde::Deserialize;

const PATTERNS: &str = include_str!("patterns.json");
/// Stands for an escape in the view that is no part of a token.
const BREAK: char = '\u{1}';

/// What reads the text after the secrets are gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// The replayed app, so everything next to a secret must stay. A control character ends a token.
    App,
    /// Only a person or a log. A token that a control character splits is still found.
    Person,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Start {
    Any,
    Word,
    Part,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Escapes {
    #[default]
    Decode,
    Keep,
}

#[derive(Deserialize)]
struct RuleText {
    start: Start,
    #[serde(default)]
    escapes: Escapes,
    #[serde(default)]
    ignore_case: bool,
    only: Option<String>,
    head: String,
    tail: String,
}

#[derive(Deserialize)]
struct File {
    escape: String,
    rules: Vec<RuleText>,
}

#[derive(Clone, Debug)]
struct Rule {
    start: Start,
    escapes: Escapes,
    head: Regex,
    tail: Regex,
}

#[derive(Clone, Debug)]
pub struct Scanner {
    escape: Regex,
    rules: Vec<Rule>,
}

/// An escape: its place in the view, and in the text.
#[derive(Clone, Debug)]
struct Piece {
    view: Range<usize>,
    text: Range<usize>,
}

struct View<'a> {
    text: Cow<'a, str>,
    pieces: Vec<Piece>,
}

impl Scanner {
    /// The rules of `product`: `cli` or `cloud`.
    ///
    /// # Panics
    /// Never: the built-in rules are fixed and valid.
    #[must_use]
    pub fn new(product: &str) -> Self {
        let file: File = serde_json::from_str(PATTERNS).expect("built-in rules");
        let regex = |text: &str| Regex::new(text).expect("built-in rule");
        let own = |rule: &RuleText| rule.only.as_ref().is_none_or(|only| only == product);
        let rules = file.rules.into_iter().filter(own).map(|rule| {
            let case = if rule.ignore_case { "(?i)" } else { "" };
            Rule {
                start: rule.start,
                escapes: rule.escapes,
                head: regex(&format!("{case}{}", rule.head)),
                tail: regex(&format!(r"{case}\A(?:{})", rule.tail)),
            }
        });
        Self { escape: regex(&file.escape), rules: rules.collect() }
    }

    /// Where the secrets of `text` are, rule by rule. Two of them can overlap.
    #[must_use]
    pub fn find(&self, text: &str, reader: Reader) -> Vec<Range<usize>> {
        let decoded = View::new(text, &self.escape, reader);
        let same = |piece: &Piece| Piece { view: piece.text.clone(), text: piece.text.clone() };
        let pieces = decoded.pieces.iter().map(same).collect();
        let kept = View { text: Cow::Borrowed(text), pieces };
        let mut out = Vec::new();
        for rule in &self.rules {
            let view = if rule.escapes == Escapes::Keep { &kept } else { &decoded };
            rule.find(view, &mut out);
        }
        out
    }
}

impl Rule {
    fn find(&self, view: &View, out: &mut Vec<Range<usize>>) {
        let mut at = 0;
        while let Some(head) = self.head.find_at(&view.text, at) {
            at = head.start() + 1;
            if !view.starts(self.start, head.start()) {
                continue;
            }
            let Some(tail) = self.tail.captures(&view.text[head.end()..]) else { continue };
            at = head.end() + tail[0].len();
            if tail.name("no").is_some() {
                continue;
            }
            let secret = tail.name("secret").map(|m| head.end() + m.start()..head.end() + m.end());
            out.push(view.in_text(&secret.unwrap_or(head.start()..at)));
        }
    }
}

impl<'a> View<'a> {
    fn new(text: &'a str, escape: &Regex, reader: Reader) -> Self {
        let (mut out, mut pieces, mut copied) = (String::new(), Vec::new(), 0);
        for found in escape.captures_iter(text) {
            let raw = found.get_match();
            out += &text[copied..raw.start()];
            let from = out.len();
            if found.name("mark").is_some() {
                // The letter of `\n` can also be the first one of a token in a path: `C:\npm_x`.
                out += raw.as_str();
            } else if found.name("code").is_some() {
                out.push(decoded(raw.as_str()));
            } else if reader == Reader::App {
                out.push(BREAK);
            }
            pieces.push(Piece { view: from..out.len(), text: raw.range() });
            copied = raw.end();
        }
        if pieces.is_empty() {
            return Self { text: Cow::Borrowed(text), pieces };
        }
        out += &text[copied..];
        Self { text: Cow::Owned(out), pieces }
    }

    /// True when a token can start at `at`. A word also starts after an escape, whose last letter
    /// sticks to it.
    fn starts(&self, start: Start, at: usize) -> bool {
        let before = at.checked_sub(1).map(|at| self.text.as_bytes()[at]);
        start == Start::Any
            || !before.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || start == Start::Part && before == Some(b'_')
            || self.pieces.binary_search_by_key(&at, |piece| piece.view.end).is_ok()
    }

    fn in_text(&self, range: &Range<usize>) -> Range<usize> {
        let map = |at: usize, before: usize| match self.pieces[..before].last() {
            // An end can be inside a piece that the view holds as it is.
            Some(piece) if at < piece.view.end => at + piece.text.start - piece.view.start,
            Some(piece) => at - piece.view.end + piece.text.end,
            None => at,
        };
        // An escape right before the secret, or right after it, is no part of it.
        let start = self.pieces.partition_point(|piece| piece.view.end <= range.start);
        let end = self.pieces.partition_point(|piece| piece.view.start < range.end);
        map(range.start, start)..map(range.end, end)
    }
}

/// The character of an escape when a token can hold it.
fn decoded(escape: &str) -> char {
    if escape == r"\/" {
        return '/';
    }
    let code = u32::from_str_radix(escape.trim_start_matches(['\\', 'u', 'x', '%']), 16);
    let char = code.ok().and_then(char::from_u32).unwrap_or(BREAK);
    if char.is_ascii_alphanumeric() || "+/=_.~-".contains(char) { char } else { BREAK }
}

/// Replaces `found` in `text`. `with` gets each secret, also one inside another. Secrets that
/// overlap go as one.
pub fn replace(
    text: &mut String,
    mut found: Vec<Range<usize>>,
    mut with: impl FnMut(&str) -> String,
) {
    if found.is_empty() {
        return;
    }
    found.sort_by_key(|secret| (secret.start, secret.end));
    found.dedup();
    let (mut out, mut copied) = (String::with_capacity(text.len()), 0);
    let mut rest = found.as_slice();
    while let Some(first) = rest.first() {
        let mut whole = first.clone();
        let mut count = 0;
        while let Some(next) = rest.get(count).filter(|n| count == 0 || n.start < whole.end) {
            whole.end = whole.end.max(next.end);
            count += 1;
        }
        let (parts, after) = rest.split_at(count);
        for part in parts.iter().filter(|part| **part != whole) {
            with(&text[part.clone()]);
        }
        out += &text[copied..whole.start];
        out += &with(&text[whole.clone()]);
        (copied, rest) = (whole.end, after);
    }
    out += &text[copied..];
    *text = out;
}
