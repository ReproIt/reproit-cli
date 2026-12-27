//! Secrets in free text: fixed patterns, and quoted `name: "value"` pairs with a blocked name.

use regex::{Captures, Regex};

use super::{field_form, is_blocked_field};

/// Patterns for secrets in free text. Group 1, when present, is the secret part of the match.
/// The Node and Python redactors hold their own copy, for backtracking engines.
const PATTERNS: &[&str] = &[
    // Query values of a presigned URL, such as X-Amz-Signature, and URL userinfo.
    r#"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)"#,
    r#"://([^/\s@"']+)@"#,
    r"\breproit_live_[A-Za-z0-9_-]+",
    r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)",
    r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*",
    // From here to `whsec_`, the prefixes, lengths, and boundaries are those of the Cloud. Nothing
    // else looks like them, so text that sticks to the front must not hide the token.
    r"\b(?:AKIA|ASIA)[0-9A-Z]{16}",
    r"(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{16,}(?:\.[A-Za-z0-9_-]+)*",
    r"(?:xox[abp]|xapp)-[A-Za-z0-9-]{10,}",
    r"AIza[A-Za-z0-9_-]{30,}",
    r"glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*",
    // No `_` in the run, so that `npm_config_cache` stays.
    r"npm_[A-Za-z0-9]{30,}",
    r"whsec_[A-Za-z0-9+/=]{16,}",
    r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+",
    r"\bsk-[A-Za-z0-9_-]{8,}",
    // The whole header value after `Cookie:` in free text, such as a failure notice.
    r"(?i)\bcookie:\s*([^\r\n]+)",
    // `_` also starts a name, as in `client_secret=`. A leading backslash is an escaped quote.
    r#"(?i)(?:\b|_)(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*(\\*[^\s&;"'\\][^\s&;"']*)"#,
];

/// A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and their escaped
/// forms. Group 2 holds the backslashes before the quote, group 3 the quote.
const QUOTED: &str = r#"([A-Za-z0-9_.-]+)(?:\\*["'])?\]?[ \t]*[:=][ \t]*(\\*)(["'])"#;

#[derive(Clone, Debug)]
pub(super) struct Patterns {
    quoted: Regex,
    list: Vec<Regex>,
}

impl Patterns {
    pub(super) fn new() -> Self {
        let compile = |re: &&str| Regex::new(re).expect("built-in pattern");
        Self { quoted: compile(&QUOTED), list: PATTERNS.iter().map(compile).collect() }
    }

    /// Rewrites each secret in `text` with `with(secret)`, keeping any text around it.
    pub(super) fn replace(
        &self,
        fields: &[String],
        text: &mut String,
        mut with: impl FnMut(&str) -> String,
    ) {
        self.quoted_values(fields, text, &mut with);
        for re in &self.list {
            if !re.is_match(text) {
                continue;
            }
            let swap = |caps: &Captures| {
                let whole = caps.get(0).unwrap();
                let secret = caps.get(1).unwrap_or(whole);
                let (start, end) = (secret.start() - whole.start(), secret.end() - whole.start());
                let whole = whole.as_str();
                format!("{}{}{}", &whole[..start], with(secret.as_str()), &whole[end..])
            };
            *text = re.replace_all(text, swap).into_owned();
        }
    }

    fn quoted_values(
        &self,
        fields: &[String],
        text: &mut String,
        with: &mut impl FnMut(&str) -> String,
    ) {
        let (mut out, mut copied, mut at) = (String::new(), 0, 0);
        while let Some(head) = self.quoted.captures_at(text, at) {
            let quote = head.get(3).unwrap();
            at = quote.end();
            if !is_secret_name(fields, &head[1]) {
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

pub(super) fn is_secret_name(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    is_blocked_field(fields, name) || form.ends_with("pwd") || form == "reproitkey"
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
