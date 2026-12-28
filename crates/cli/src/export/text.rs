//! Texts with a structure: JSON, URLs, form pairs, and SQL. Only the values change, and every other
//! byte stays, so that the app and the matcher read the same structure.

use reproit_engine::CUT;
use reproit_engine::wire::http::{edit_pairs, escaped_byte, percent_decode};
use reproit_engine::wire::json::{edit_values, requote};

use super::scrubber::Scrubber;
use crate::show::mask::Statement;
use crate::show::masker::Masker;
use crate::show::tokens::{Part, is_json_key, parts};

impl Scrubber {
    /// The JSON object or list in `text` with synthetic values, or `None` when it is none.
    pub fn json(&mut self, name: &str, text: &str) -> Option<String> {
        edit_values(text, |place, raw| {
            let old = raw.text();
            let name = place.names.last().map_or(name, String::as_str);
            let kept = place.names.iter().any(|name| self.keeps_column(name));
            match raw.first() {
                b'"' => {
                    let text: String = serde_json::from_str(old).ok()?;
                    let new = match place.is_name {
                        true if kept => return None,
                        true => self.name(&text),
                        false if kept => {
                            self.keep_value(name, &text);
                            return None;
                        }
                        false => self.value(name, &text, self.is_private(name)),
                    };
                    (new != text).then(|| requote(old, &new))
                }
                b'{' | b'[' => None,
                _ if kept => {
                    self.keep_value(name, old);
                    None
                }
                _ => self.number(old, self.is_private(name), true),
            }
        })
    }

    /// A URL with a synthetic host and no login or port. The words of its path stay.
    pub fn url(&mut self, url: &str) -> String {
        let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = rest[..end].rsplit('@').next().unwrap_or_default();
        let host =
            if host.starts_with('[') { host } else { host.split(':').next().unwrap_or(host) };
        let (scheme, host) =
            (self.name(scheme), if host.is_empty() { String::new() } else { self.host(host) });
        format!("{scheme}://{host}{}", self.target(&rest[end..]))
    }

    /// The path and the query of a request or a URL.
    pub fn target(&mut self, target: &str) -> String {
        let (target, fragment) =
            target.split_once('#').map_or((target, None), |(t, f)| (t, Some(f)));
        let (path, query) = target.split_once('?').map_or((target, None), |(p, q)| (p, Some(q)));
        let path: Vec<String> = path.split('/').map(|part| self.segment(part)).collect();
        let mut out = path.join("/");
        if let Some(query) = query {
            out = out + "?" + &self.pairs(query);
        }
        if let Some(fragment) = fragment {
            let text = percent_decode(fragment, false);
            out = out + "#" + &self.part(fragment, "", &text, false);
        }
        out
    }

    fn segment(&mut self, raw: &str) -> String {
        const PAGES: [&str; 5] = [".json", ".xml", ".html", ".php", ".csv"];
        let text = percent_decode(raw, false);
        let word = PAGES.iter().find_map(|end| text.strip_suffix(end)).unwrap_or(&text);
        if self.is_route_word(word) {
            return raw.to_owned();
        }
        self.part(raw, "", &text, false)
    }

    /// One part of a URL or a form, whose text is `text`. It keeps its bytes when nothing in it
    /// changes.
    fn part(&mut self, raw: &str, name: &str, text: &str, plus_is_space: bool) -> String {
        let new = self.text(name, text);
        if new == text { raw.to_owned() } else { encode_as(&new, raw, plus_is_space) }
    }

    /// `name=value` pairs joined by `&`, as in a query or a form.
    pub fn pairs(&mut self, pairs: &str) -> String {
        edit_pairs(pairs, |raw_name, raw| {
            let name = percent_decode(raw_name, true);
            // With no `=` it can be a name or a value, such as a token.
            let Some(raw) = raw else { return self.part(raw_name, "", &name, true) };
            let new = self.name(&name);
            let shown =
                if new == name { raw_name.to_owned() } else { encode_as(&new, raw_name, true) };
            let value = self.part(raw, &name, &percent_decode(raw, true), true);
            format!("{shown}={value}")
        })
    }

    /// The statement with synthetic values, and whether its numbers can be private.
    pub fn sql(&mut self, sql: &str, mysql: bool) -> (String, bool) {
        let redactor = self.redactor.clone();
        let masker = Masker::new(&redactor, std::collections::BTreeSet::new());
        let private = Statement::read(sql, mysql, &masker).writes_secret;
        let mut out = String::new();
        let mut set = Set::Start;
        for (part, from, to) in parts(sql, mysql) {
            let raw = &sql[from..to];
            set.step(part, raw);
            match part {
                Part::Space | Part::Param => out += raw,
                Part::Symbol => out += if raw.is_ascii() { raw } else { "?" },
                Part::Word if set == Set::Value && !is_setting(raw) => out += &self.opaque(raw),
                Part::Word => {
                    self.schema_name(raw);
                    out += raw;
                }
                Part::Number => {
                    let new = if private { self.opaque(raw) } else { self.text("", raw) };
                    out += &new;
                }
                Part::Comment => {
                    let mark = ["--", "#"].into_iter().find(|mark| raw.starts_with(mark));
                    if mark.is_none() && !raw.ends_with("*/") {
                        return (out + "/*" + &self.opaque(raw) + CUT, private);
                    }
                    let text = self.opaque(raw);
                    out.extend(mark.map_or(["/*", &text, "*/"], |mark| [mark, &text, ""]));
                }
                Part::Quoted => {
                    let (open, close) =
                        (&raw[..1], if raw.starts_with('[') { "]" } else { &raw[..1] });
                    let Some(name) = raw[1..].strip_suffix(close) else {
                        return (out + open + &self.opaque(raw) + CUT, private);
                    };
                    self.schema_name(name);
                    let plain = self.is_name(&name.replace(' ', "_"));
                    let shown = if plain { name.to_owned() } else { self.opaque(name) };
                    out = out + open + &shown + close;
                }
                Part::Literal => {
                    let key = is_json_key(sql, from);
                    let Some(text) = self.literal(raw, key) else {
                        return (out + &raw[..1] + &self.opaque(raw) + CUT, private);
                    };
                    out += &text;
                }
            }
        }
        (out, private)
    }

    /// `None` when the end of the literal is not certain.
    fn literal(&mut self, raw: &str, is_key: bool) -> Option<String> {
        if let Some(after) = raw.strip_prefix('$') {
            let mark = &raw[..=after.find('$')? + 1];
            let text = raw.strip_prefix(mark)?.strip_suffix(mark)?;
            let named = mark == "$$" || self.is_name(mark.trim_matches('$'));
            return named.then(|| format!("{mark}{}{mark}", self.opaque(text)));
        }
        let quote = &raw[..1];
        let inner = raw[1..].strip_suffix(quote).filter(|text| !text.contains('\\'))?;
        let text = inner.replace(&quote.repeat(2), quote);
        let path = |text: &str| {
            let parts = text.trim_matches(['{', '}']).split(',').map(str::trim).collect::<Vec<_>>();
            parts.iter().all(|part| self.is_name(part))
        };
        if is_key && path(&text) {
            return Some(raw.to_owned());
        }
        let new = self.text("", &text);
        let new = if new == text { inner.to_owned() } else { new.replace(quote, &quote.repeat(2)) };
        Some(format!("{quote}{new}{quote}"))
    }
}

/// Where a `SET` statement is. Its value can be a bare word: `SET ROLE alice`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Start,
    Name,
    Value,
    Other,
}

impl Set {
    fn step(&mut self, part: Part, raw: &str) {
        let is = |words: &[&str]| words.iter().any(|word| raw.eq_ignore_ascii_case(word));
        *self = match (*self, part) {
            (now, Part::Space | Part::Comment) => now,
            (_, Part::Symbol) if raw == ";" => Self::Start,
            (Self::Start, _) if is(&["set"]) => Self::Name,
            (Self::Start, _) => Self::Other,
            (Self::Name, Part::Symbol) if raw == "=" => Self::Value,
            // The next word is the value, and this one is checked as a setting.
            (Self::Name, Part::Word) if is(&["to", "role", "authorization"]) => Self::Value,
            (now, _) => now,
        };
    }
}

/// The words of a `SET` that are no data.
fn is_setting(word: &str) -> bool {
    const WORDS: [&str; 14] = [
        "to",
        "role",
        "authorization",
        "on",
        "off",
        "true",
        "false",
        "default",
        "local",
        "utf8",
        "utf8mb4",
        "iso",
        "none",
        "public",
    ];
    WORDS.iter().any(|known| word.eq_ignore_ascii_case(known))
}

/// `new` written as the app wrote `raw`: each sign keeps the form that it had there, such as
/// `%3A`, `%3a`, `+`, `%20`, or a bare `:`. The app then sends the same bytes for the new value.
/// A letter or a digit is never escaped, so nothing of the old value is in the result.
fn encode_as(new: &str, raw: &str, plus_is_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut forms: [Option<&str>; 128] = [None; 128];
    let (mut lower, mut at) = (false, 0);
    while let Some(&byte) = bytes.get(at) {
        let (sign, len) = match escaped_byte(&bytes[at..]) {
            Some(escaped) => {
                lower |= bytes[at + 1..at + 3].iter().any(u8::is_ascii_lowercase);
                (escaped, 3)
            }
            None if byte == b'+' && plus_is_space => (b' ', 1),
            None => (byte, 1),
        };
        if sign.is_ascii() && !sign.is_ascii_alphanumeric() {
            forms[usize::from(sign)].get_or_insert(&raw[at..at + len]);
        }
        at += len;
    }
    // Bare text over ASCII stays bare.
    let bare = !raw.is_ascii();
    let mut out = String::new();
    for sign in new.chars() {
        let form = sign.is_ascii().then(|| forms[sign as usize % 128]).flatten();
        if let Some(form) = form {
            out += form;
        } else if sign.is_ascii_alphanumeric()
            || "-_.~@:".contains(sign)
            || bare && !sign.is_ascii()
        {
            out.push(sign);
        } else {
            for byte in sign.encode_utf8(&mut [0; 4]).bytes() {
                let hex = format!("%{byte:02X}");
                out += &if lower { hex.to_ascii_lowercase() } else { hex };
            }
        }
    }
    out
}
