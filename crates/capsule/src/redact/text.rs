//! Secrets in free text: fixed patterns, and quoted `name: "value"` pairs with a blocked name.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::{MASK, counts_tokens, field_form, is_blocked_field};

/// Where a word starts, for `{start}` in a pattern. The last letter of an escape (`\n`, `%0A`) or of
/// a terminal color sticks to a token in escaped text, and there `\b` does not match.
const START: &str = concat!(
    r"(?:\b|\\[abefnrtv0]|\\u[0-9A-Fa-f]{4}|\\x[0-9A-Fa-f]{2}|%[0-9A-Fa-f]{2}",
    r"|(?:\[|%5[Bb])[0-9;]{0,8}m)"
);

/// Patterns for secrets in free text. Group 1, when present, is the secret part of the match.
/// The Node and Python redactors hold their own copy, for backtracking engines.
const PATTERNS: &[&str] = &[
    // Query values of a presigned URL, such as X-Amz-Signature, and URL userinfo.
    r#"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)"#,
    r#"://([^/\s@"']+)@"#,
    r"{start}(reproit_live_[A-Za-z0-9_-]+)",
    r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    r"(?i){start}bearer\s+([A-Za-z0-9._~+/=-]+)",
    r"{start}(eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)",
    // From here to `whsec_`, the prefixes, lengths, and boundaries are those of the Cloud. Nothing
    // else looks like them, so text that sticks to the front must not hide the token.
    r"{start}((?:AKIA|ASIA)[0-9A-Z]{16})",
    r"(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{16,}(?:\.[A-Za-z0-9_-]+)*",
    r"(?:xox[abp]|xapp)-[A-Za-z0-9-]{10,}",
    r"AIza[A-Za-z0-9_-]{30,}",
    r"glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*",
    // No `_` in the run, so that `npm_config_cache` stays.
    r"npm_[A-Za-z0-9]{30,}",
    r"whsec_(?:[A-Za-z0-9+/=]|%2[BbFf]|%3[Dd]){16,}",
    r"{start}((?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+)",
    r"{start}(sk-[A-Za-z0-9_-]{8,})",
    // The whole header value after `Cookie:` in free text, such as a failure notice.
    r"(?i){start}cookie:\s*([^\r\n]+)",
    // `_` also starts a name, as in `client_secret=`. A leading backslash is an escaped quote.
    r#"(?i)(?:{start}|_)(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*(\\*[^\s&;"'\\][^\s&;"']*)"#,
];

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
    list: Vec<Regex>,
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
        let compile =
            |re: &str| Regex::new(&re.replace("{start}", START)).expect("built-in pattern");
        Self {
            quoted: compile(QUOTED),
            list: PATTERNS.iter().map(|re| compile(re)).collect(),
            read_only: READ_ONLY.map(compile),
            hex: compile(HEX),
        }
    }

    /// Rewrites each secret in `text` with `with(secret)`, keeping any text around it.
    pub(super) fn replace(
        &self,
        fields: &[String],
        text: &mut String,
        mut with: impl FnMut(&str) -> String,
    ) {
        self.quoted_values(|name| is_secret_name(fields, name), text, &mut with);
        self.list.iter().for_each(|re| swap(re, text, |_| true, &mut with));
    }

    /// Masks bytes in hex that name a secret or hold a token, because no pattern can read them.
    pub(super) fn mask_hex(&self, fields: &[String], text: &mut String) {
        let hides = |caps: &Captures| {
            let bytes = hex::decode(&caps[1]).unwrap_or_default();
            let plain = String::from_utf8_lossy(&bytes);
            let mut masked = plain.clone().into_owned();
            self.replace(fields, &mut masked, |_| MASK.to_owned());
            let mut words = plain.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')));
            masked != plain || words.any(|word| is_secret_name(fields, word) || is_pin(word))
        };
        swap(&self.hex, text, hides, &mut |_| MASK.to_owned());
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
        self.quoted_values(is_pin, text, &mut |_| MASK.to_owned());
        self.read_only.iter().for_each(|re| swap(re, text, secret, &mut |_| MASK.to_owned()));
    }

    fn quoted_values(
        &self,
        is_secret: impl Fn(&str) -> bool,
        text: &mut String,
        with: &mut impl FnMut(&str) -> String,
    ) {
        let (mut out, mut copied, mut at) = (String::new(), 0, 0);
        while let Some(head) = self.quoted.captures_at(text, at) {
            let quote = head.get(3).unwrap();
            at = quote.end();
            if !is_secret(&head[1]) {
                continue;
            }
            let end = at + value_len(&text[at..], quote.as_str().as_bytes()[0], head[2].len());
            if end > at {
                out.push_str(&text[copied..at]);
                out.push_str(&with(&text[at..end]));
                copied = end;
            }
            at = end;
        }
        if copied > 0 {
            out.push_str(&text[copied..]);
            *text = out;
        }
    }
}

/// Rewrites the secret of each match that `is_secret` accepts: the group `value`, the first group,
/// or the whole match.
fn swap(
    re: &Regex,
    text: &mut String,
    is_secret: impl Fn(&Captures) -> bool,
    with: &mut impl FnMut(&str) -> String,
) {
    if !re.is_match(text) {
        return;
    }
    let swap = |caps: &Captures| {
        let whole = caps.get(0).unwrap();
        if !is_secret(caps) {
            return whole.as_str().to_owned();
        }
        let secret = caps.name("value").or(caps.get(1)).unwrap_or(whole);
        let (start, end) = (secret.start() - whole.start(), secret.end() - whole.start());
        let whole = whole.as_str();
        format!("{}{}{}", &whole[..start], with(secret.as_str()), &whole[end..])
    };
    *text = re.replace_all(text, swap).into_owned();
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
