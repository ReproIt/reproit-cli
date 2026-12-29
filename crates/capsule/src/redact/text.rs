//! Secrets in free text: the rules of [`super::scan`], and values with a secret name.

use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::scan::{Reader, Scanner, replace};
use super::{MASK, counts_tokens, field_form, is_blocked_field};

/// A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and their escaped
/// forms. Group 2 holds the backslashes before the quote, group 3 the quote.
const QUOTED: &str = r#"([A-Za-z0-9_.-]+)(?:\\*["'])?\]?[ \t]*[:=][ \t]*(\\*)(["'])"#;

/// Values with a secret name in a text that is only read, such as an error message. Record time
/// leaves them, because in the code or the markup of a reply they are most often no secrets.
const READ_ONLY: [&str; 4] = [
    // A number in JSON, or in an object as JavaScript prints it.
    r#"(?<name>[A-Za-z0-9_.-]+)(?:\\*["'])?\s*[:=]\s*(?<value>-?[0-9][0-9.]*)"#,
    r#"(?<last>[A-Za-z0-9_.-]+)=(?<value>\\*[^\s&;"'\\][^\s&;"']*)"#,
    // The value of a unique column in a driver error, which names the column or the index.
    r"Key \((?<name>[^\r\n]+?)\)=\((?<value>[^\r\n]+?)\) (?:already|is not|conflicts)",
    r"Duplicate entry '(?<value>[^\r\n]+?)' for key '(?<name>[^'\r\n]+)'",
];

/// Bytes in hex, as `reproit show` (`0x`) and Postgres (`\x`) write them.
const HEX: &str = r"(?:0x|\\x)((?:[0-9A-Fa-f]{2}){4,})";

#[derive(Clone, Debug)]
pub(super) struct Patterns {
    quoted: Regex,
    scanner: Scanner,
    read_only: [Regex; 4],
    hex: Regex,
}

impl Patterns {
    /// The patterns are compiled once in a process, because that takes longer than their use.
    pub(super) fn new() -> Self {
        static BUILT: LazyLock<Patterns> = LazyLock::new(Patterns::compile);
        BUILT.clone()
    }

    fn compile() -> Self {
        let compile = |re: &str| Regex::new(re).expect("built-in pattern");
        Self {
            quoted: compile(QUOTED),
            scanner: Scanner::new("cli"),
            read_only: READ_ONLY.map(compile),
            hex: compile(HEX),
        }
    }

    /// Rewrites each secret in `text` with `with(secret)`, keeping any text around it.
    pub(super) fn replace(
        &self,
        fields: &[String],
        text: &mut String,
        reader: Reader,
        with: impl FnMut(&str) -> String,
    ) {
        let mut found = self.quoted_values(|name| is_secret_name(fields, name), text);
        found.extend(self.scanner.find(text, reader));
        replace(text, found, with);
    }

    /// Masks bytes in hex that name a secret or hold a token, because no pattern can read them.
    pub(super) fn mask_hex(&self, fields: &[String], text: &mut String) {
        let hides = |caps: &Captures| {
            let bytes = hex::decode(&caps[1]).unwrap_or_default();
            let plain = String::from_utf8_lossy(&bytes);
            let mut masked = plain.clone().into_owned();
            self.replace(fields, &mut masked, Reader::Person, |_| MASK.to_owned());
            let mut words = plain.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')));
            masked != plain || words.any(|word| is_secret_name(fields, word) || is_pin(word))
        };
        mask_matches(&self.hex, text, hides);
    }

    /// Masks what `replace` leaves in a text that no app reads again.
    pub(super) fn mask_read_only(&self, fields: &[String], text: &mut String) {
        let secret = |caps: &Captures| match (caps.name("name"), caps.name("last")) {
            (Some(name), _) => {
                let count =
                    caps["value"].parse::<f64>().is_ok() && counts_tokens(fields, name.as_str());
                !count && (is_secret_name(fields, name.as_str()) || is_pin(name.as_str()))
            }
            (None, last) => last.is_none_or(|name| {
                let form = field_form(name.as_str());
                is_secret_name(&[], &form)
                    || is_pin(&form)
                    || fields.iter().any(|f| form.ends_with(f))
            }),
        };
        self.mask_hex(fields, text);
        let pins = self.quoted_values(is_pin, text);
        replace(text, pins, |_| MASK.to_owned());
        self.read_only.iter().for_each(|re| mask_matches(re, text, secret));
    }

    /// The quoted values of the names that `is_secret` accepts.
    fn quoted_values(&self, is_secret: impl Fn(&str) -> bool, text: &str) -> Vec<Range<usize>> {
        let (mut out, mut at) = (Vec::new(), 0);
        while let Some(head) = self.quoted.captures_at(text, at) {
            at = head.get_match().end();
            if is_secret(&head[1]) {
                let end = at + value_len(&text[at..], head[3].as_bytes()[0], head[2].len());
                out.extend((end > at).then_some(at..end));
                at = end;
            }
        }
        out
    }
}

/// Masks the group `value`, or else the first group, of each match that `is_secret` accepts.
fn mask_matches(re: &Regex, text: &mut String, is_secret: impl Fn(&Captures) -> bool) {
    let secrets = re.captures_iter(text).filter(|caps| is_secret(caps));
    let found = secrets.filter_map(|caps| Some(caps.name("value").or(caps.get(1))?.range()));
    let found = found.collect();
    replace(text, found, |_| MASK.to_owned());
}

pub(super) fn is_secret_name(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    is_blocked_field(fields, name) || form.ends_with("pwd") || form == "reproitkey"
}

/// Record time leaves a PIN, because `pin` can also be a place on a map, and a wrong placeholder
/// would change what replay gives the app.
pub(super) fn is_pin(name: &str) -> bool {
    field_form(name).ends_with("pin")
}

/// The length of a quoted value whose opening quote follows `depth` backslashes. It ends at the
/// quote with the same escaping, at a quote of an outer string, or at the end of the line, so an
/// unterminated value is masked too.
fn value_len(rest: &str, quote: u8, depth: usize) -> usize {
    let mut slashes = 0;
    for (at, byte) in rest.bytes().enumerate() {
        match byte {
            b'\\' => {
                slashes += 1;
                continue;
            }
            b'\r' | b'\n' => return at,
            _ if byte == quote => {
                if slashes < depth {
                    return at - slashes;
                }
                if slashes % (2 * depth + 2) == depth {
                    return at - depth;
                }
            }
            _ => {}
        }
        slashes = 0;
    }
    rest.len()
}
