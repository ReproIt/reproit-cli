//! SQL without its values: names and keywords stay, and each literal becomes `?`.
//!
//! Servers read some texts in different ways. Where that could hide the end of a literal, the
//! rest of the statement is dropped, because a wrong guess would show a value.

use reproit_record::Protocol;

const CUT: &str = "<cut>";
const MAX_CHARS: usize = 4_000;
/// The longest name in Postgres is 63 bytes. A longer word can be a value.
const MAX_NAME_CHARS: usize = 64;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn is_name(text: &str) -> bool {
    text.len() <= MAX_NAME_CHARS
        && text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_ascii() && is_word(c))
}

/// The length of the start of `text` whose characters are all part of a word.
fn word_len(text: &str) -> usize {
    text.find(|c| !is_word(c)).unwrap_or(text.len())
}

/// The statement of `protocol` with `?` for each literal, and without comments.
#[must_use]
pub fn skeleton(sql: &str, protocol: Protocol) -> String {
    let (mut out, mut rest, mut set) = (String::new(), sql, Set::Start);
    while let Some(first) = rest.chars().next() {
        if out.len() > MAX_CHARS {
            return cut(&out);
        }
        let Some((used, piece)) = next(rest, first, protocol) else {
            return cut(&out);
        };
        rest = &rest[used..];
        match piece {
            None if out.is_empty() || out.ends_with(' ') => {}
            None => out.push(' '),
            Some(piece) => {
                if let Some(piece) = set.step(piece) {
                    out += &piece;
                }
            }
        }
    }
    out.trim_end().to_owned()
}

fn cut(out: &str) -> String {
    format!("{} {CUT}", out.trim_end()).trim_start().to_owned()
}

/// The length of the next token, and its shown text (`None` for a space or a comment). `None`
/// when its end is not certain.
fn next(rest: &str, first: char, protocol: Protocol) -> Option<(usize, Option<String>)> {
    let mysql = protocol == Protocol::Mysql;
    let dashes = rest.strip_prefix("--");
    // MySQL reads `--x` as two minus signs.
    let dashes =
        dashes.is_some_and(|r| !mysql || r.is_empty() || r.starts_with(char::is_whitespace));
    if dashes || mysql && first == '#' {
        return Some((rest.find('\n').unwrap_or(rest.len()), None));
    }
    if let Some(body) = rest.strip_prefix("/*") {
        let end = body.find("*/")?;
        // Postgres nests comments and MySQL does not. MySQL runs the text of `/*! ... */`.
        let clear = !body[..end].contains("/*") && !body.starts_with('!');
        return clear.then_some((end + 4, None));
    }
    let value = |used| Some((used, Some("?".to_owned())));
    match first {
        _ if first.is_whitespace() => Some((first.len_utf8(), None)),
        '\'' => value(quoted(rest, '\'')?),
        '"' | '`' => name(rest, first, protocol == Protocol::Postgres || first == '`'),
        '[' if protocol == Protocol::Mssql => name(rest, ']', true),
        '$' => {
            let word = 1 + word_len(&rest[1..]).min(rest[1..].find('$').unwrap_or(usize::MAX));
            if rest[word..].starts_with('$') {
                let mark = &rest[..=word];
                return value(rest[mark.len()..].find(mark)? + mark.len() * 2);
            }
            let is_param = word > 1 && rest[1..word].bytes().all(|b| b.is_ascii_digit());
            if is_param && word < 7 { keep(rest, word) } else { value(word) }
        }
        '@' => {
            let marks = rest.len() - rest.trim_start_matches('@').len();
            let end = marks + word_len(&rest[marks..]);
            if is_name(&rest[marks..end]) || end == marks { keep(rest, end) } else { value(end) }
        }
        '0'..='9' => value(rest.find(|c| !(is_word(c) || c == '.')).unwrap_or(rest.len())),
        _ if is_word(first) => {
            let end = word_len(rest);
            let word = &rest[..end];
            let flag = ["true", "false"].iter().any(|f| word.eq_ignore_ascii_case(f));
            if is_name(word) && !flag { keep(rest, end) } else { value(end) }
        }
        _ if first.is_ascii_punctuation() && first != '\\' => keep(rest, 1),
        _ => value(first.len_utf8()),
    }
}

#[expect(clippy::unnecessary_wraps, reason = "every arm of `next` gives the same type")]
fn keep(rest: &str, used: usize) -> Option<(usize, Option<String>)> {
    Some((used, Some(rest[..used].to_owned())))
}

/// A name in quotes, which stays when it can be nothing else.
fn name(rest: &str, close: char, is_quote: bool) -> Option<(usize, Option<String>)> {
    let used = quoted(rest, close)?;
    let shown = is_quote && is_name(&rest[1..used - 1]);
    if shown { keep(rest, used) } else { Some((used, Some("?".to_owned()))) }
}

/// The length of the text in quotes at the start of `rest`. `None` without an end, or with a
/// backslash, which only some servers read as an escape.
fn quoted(rest: &str, close: char) -> Option<usize> {
    let mut chars = rest.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => return None,
            _ if c == close && chars.next_if(|(_, next)| *next == close).is_none() => {
                return Some(at + 1);
            }
            _ => {}
        }
    }
    None
}

/// Where the scan is in a `SET` statement, whose value can be a bare word: `SET ROLE alice`.
enum Set {
    /// Before the first word of a statement.
    Start,
    /// After `SET`, before the name of the setting.
    Name,
    /// In the name, which can have dots.
    Dotted,
    Value,
    /// In a statement of another kind.
    Other,
}

impl Set {
    /// The text to show for `piece`.
    fn step(&mut self, piece: String) -> Option<String> {
        if piece == ";" {
            *self = Self::Start;
            return Some(piece);
        }
        let is = |words: &[&str]| words.iter().any(|word| piece.eq_ignore_ascii_case(word));
        match self {
            Self::Start => *self = if is(&["set"]) { Self::Name } else { Self::Other },
            Self::Name if is(&["local", "session", "global"]) => {}
            Self::Name => *self = Self::Dotted,
            Self::Dotted if piece == "." => *self = Self::Name,
            Self::Dotted => {
                *self = Self::Value;
                return Some("?".to_owned());
            }
            Self::Value => return None,
            Self::Other => {}
        }
        Some(piece)
    }
}
