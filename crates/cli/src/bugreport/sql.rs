//! SQL without its values: names and keywords stay, and each literal becomes `?`.
//!
//! Servers read some texts in different ways. Where that could hide the end of a literal, the
//! rest of the statement is dropped, because a wrong guess would show a value.

use reproit_record::Protocol;

use crate::show::tokens::{Part, inner, parts};

const CUT: &str = "<cut>";
const MAX_CHARS: usize = 4_000;
/// The longest name in Postgres is 63 bytes. A longer word can be a value.
const MAX_NAME_CHARS: usize = 64;

fn is_name(text: &str) -> bool {
    text.len() <= MAX_NAME_CHARS
        && text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}

/// The statement of `protocol` with `?` for each literal, and without comments.
#[must_use]
pub fn skeleton(sql: &str, protocol: Protocol) -> String {
    let (mut out, mut set) = (String::new(), Set::Start);
    for (part, from, to) in parts(sql, protocol) {
        let raw = &sql[from..to];
        if out.len() > MAX_CHARS || !is_certain(part, raw) {
            return format!("{} {CUT}", out.trim_end()).trim_start().to_owned();
        }
        if matches!(part, Part::Space | Part::Comment) {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else if part == Part::Number && out.ends_with("?.") {
            // The fraction of the number before it.
            out.pop();
        } else if let Some(piece) = set.step(if stays(part, raw, protocol) { raw } else { "?" }) {
            out += piece;
        }
    }
    out.trim_end().to_owned()
}

/// False when servers can read another end of `raw`, or run the text of the comment.
fn is_certain(part: Part, raw: &str) -> bool {
    match part {
        Part::Literal | Part::Quoted => inner(raw).is_some(),
        Part::Comment => raw.strip_prefix("/*").is_none_or(|text| {
            text.ends_with("*/") && !text.contains("/*") && !text.starts_with('!')
        }),
        _ => true,
    }
}

/// True for a part that can hold no value.
fn stays(part: Part, raw: &str, protocol: Protocol) -> bool {
    match part {
        Part::Word => {
            is_name(raw) && !["true", "false"].iter().any(|f| raw.eq_ignore_ascii_case(f))
        }
        // SQL Server can read `"x"` as a literal.
        Part::Quoted => {
            inner(raw).is_some_and(is_name)
                && (protocol == Protocol::Postgres || !raw.starts_with('"'))
        }
        Part::Param => {
            let name = &raw[1..];
            let number = name.len() < 6 && name.bytes().all(|b| b.is_ascii_digit());
            number || is_name(name)
        }
        Part::Symbol => raw.bytes().all(|b| b.is_ascii_punctuation() && b != b'\\'),
        _ => false,
    }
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
    fn step<'a>(&mut self, piece: &'a str) -> Option<&'a str> {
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
                return Some("?");
            }
            Self::Value => return None,
            Self::Other => {}
        }
        Some(piece)
    }
}
