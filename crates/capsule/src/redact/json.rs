//! Edits of JSON text in place. An app can use or forward a text that holds JSON as it is, so every
//! byte outside an edited value stays: the order of the names, the spaces, and the escapes.

use std::collections::HashMap;

use serde_json::Value;

pub(super) enum Scalar<'a> {
    Text(&'a str),
    Number(&'a str),
}

/// One value in a JSON text. The end of an object is found only when it is asked for, because a walk
/// meets each nested one again.
pub(super) struct Raw<'a> {
    text: &'a str,
    from: usize,
}

impl<'a> Raw<'a> {
    pub(super) fn first(&self) -> u8 {
        self.text.as_bytes()[self.from]
    }

    pub(super) fn is_container(&self) -> bool {
        matches!(self.first(), b'{' | b'[')
    }

    pub(super) fn text(&self) -> &'a str {
        &self.text[self.from..value_end(self.text, self.from)]
    }

    /// True for the name of a field.
    pub(super) fn is_name(&self) -> bool {
        self.first() == b'"' && {
            let end = value_end(self.text, self.from);
            self.text[end..].trim_start().starts_with(':')
        }
    }
}

/// Runs `edit` on each string and number of the JSON object or list in `text`, with the name of its
/// field, and writes only the changed ones again, as strings. Returns `None` when `text` is no
/// object or list.
pub(super) fn edit_json(
    text: &str,
    mut edit: impl FnMut(Option<&str>, Scalar) -> Option<String>,
) -> Option<String> {
    edit_values(text, |name, raw| {
        let changed = match raw.first() {
            b'"' => edit(name, Scalar::Text(&serde_json::from_str::<String>(raw.text()).ok()?)),
            b'-' | b'0'..=b'9' => edit(name, Scalar::Number(raw.text())),
            _ => None,
        };
        changed.map(|changed| requote(raw.text(), &changed))
    })
}

/// Runs `edit` on the JSON text of each value of the object or list in `text`, with the name of its
/// field. `Some` replaces that text. `None` keeps it, and the walk goes on inside it. The names of
/// the fields go through `edit` too, as strings with no name.
pub(super) fn edit_values(
    text: &str,
    mut edit: impl FnMut(Option<&str>, &Raw) -> Option<String>,
) -> Option<String> {
    if !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    // The walk below relies on valid JSON.
    serde_json::from_str::<Value>(text).ok()?;
    let bytes = text.as_bytes();
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    let mut name: Option<String> = None;
    while let Some(&byte) = bytes.get(at) {
        let from = at;
        at += 1;
        if byte == b',' {
            name = None;
        }
        if !matches!(byte, b'"' | b'-' | b'0'..=b'9' | b'{' | b'[' | b't' | b'f' | b'n') {
            continue;
        }
        let raw = Raw { text, from };
        let is_name = raw.is_name();
        let changed = edit(name.as_deref().filter(|_| !is_name), &raw);
        if is_name {
            name = serde_json::from_str(raw.text()).ok();
        }
        if let Some(changed) = changed {
            out += &text[copied..from];
            out += &changed;
            at = value_end(text, from);
            copied = at;
        } else if raw.is_container() {
            name = None;
        } else {
            at = value_end(text, from);
        }
    }
    Some(out + &text[copied..])
}

/// Where the value that starts at `from` ends in the valid JSON `text`.
fn value_end(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (from, 0_usize);
    loop {
        match bytes[at] {
            b'"' => {
                at += 1;
                while bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'{' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                at += 1;
            }
            b',' | b':' | b' ' | b'\t' | b'\r' | b'\n' => at += 1,
            _ => {
                let more = |b: &&u8| b.is_ascii_alphanumeric() || b"+-.".contains(b);
                at += bytes[at..].iter().take_while(more).count();
            }
        }
        if depth == 0 {
            return at;
        }
    }
}

/// `changed` as a JSON string with the escapes of `raw`, the JSON text that it came from. One writer
/// puts `ñ` and another `\u00f1`, and the rest of the text must keep its bytes.
pub(super) fn requote(raw: &str, changed: &str) -> String {
    let written = if raw.starts_with('"') { written(raw) } else { HashMap::new() };
    let mut out = String::with_capacity(changed.len() + 2);
    out.push('"');
    for c in changed.chars() {
        if let Some(form) = written.get(&c) {
            out.push_str(form);
        } else if c == '"' || c == '\\' || c.is_control() {
            let quoted = Value::from(c.to_string()).to_string();
            out.push_str(&quoted[1..quoted.len() - 1]);
        } else {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// How the JSON string `raw` writes each character that it escapes. The first form counts.
fn written(raw: &str) -> HashMap<char, &str> {
    let mut out = HashMap::new();
    let mut at = 1;
    while let Some(found) = raw[at..].find('\\') {
        let from = at + found;
        let unit = |at: usize| u16::from_str_radix(raw.get(at + 2..at + 6)?, 16).ok();
        at = match raw.as_bytes()[from + 1] {
            b'u' if unit(from).is_some_and(|unit| (0xD800..0xDC00).contains(&unit)) => from + 12,
            b'u' => from + 6,
            _ => from + 2,
        };
        let form = &raw[from..at];
        let decoded = serde_json::from_str::<String>(&format!("\"{form}\"")).ok();
        if let Some(c) = decoded.and_then(|text| text.chars().next()) {
            out.entry(c).or_insert(form);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Scalar, edit_json, edit_values, requote};

    #[test]
    fn a_changed_string_keeps_the_escapes_of_its_writer() {
        let cases = [
            (r#""ma\u00f1ana KEY""#, "mañana tok", r#""ma\u00f1ana tok""#),
            (r#""mañana KEY""#, "mañana tok", r#""mañana tok""#),
            (r#""\u0027a\/b\ud83d\ude00 KEY""#, "'a/b😀 tok", r#""\u0027a\/b\ud83d\ude00 tok""#),
            (r#""\u0022q\u005C KEY""#, "\"q\\ tok", r#""\u0022q\u005C tok""#),
            (r#""a\nb KEY""#, "a\nb\ttok\"", r#""a\nb\ttok\"""#),
            ("12", "tok", r#""tok""#),
        ];
        for (raw, changed, want) in cases {
            assert_eq!(requote(raw, changed), want, "{raw}");
        }
    }

    #[test]
    fn only_the_edited_value_changes() {
        let text =
            " {\"z\" : 1.50,\t\"a\":[ \"x\", {\"b\":-2e+3} ],\"\\u0061\":true , \"k\": \"x\"}\n";
        let same = edit_json(text, |_, _| None);
        assert_eq!(same.as_deref(), Some(text));
        let mut seen = Vec::new();
        let edited = edit_json(text, |name, scalar| match scalar {
            Scalar::Text(value) => {
                seen.push((name.map(str::to_owned), value.to_owned()));
                (value == "x" && name == Some("k")).then(|| "y".to_owned())
            }
            Scalar::Number(value) => (value == "-2e+3").then(|| "n".to_owned()),
        });
        let want = text.replace("-2e+3", "\"n\"").replace(": \"x\"", ": \"y\"");
        assert_eq!(edited, Some(want));
        assert!(seen.contains(&(None, "x".to_owned())), "a list has no name: {seen:?}");
    }

    #[test]
    fn a_whole_value_goes_with_all_that_it_holds() {
        let text = r#"{"b": {"x": ["}", 1]}, "c": null, "d": [ ] }"#;
        let edited = edit_values(text, |name, _| (name == Some("b")).then(|| "0".to_owned()));
        assert_eq!(edited.as_deref(), Some(r#"{"b": 0, "c": null, "d": [ ] }"#));
        assert_eq!(edit_values("\"text\"", |_, _| None), None);
        assert_eq!(edit_values("{\"a\":", |_, _| None), None);
    }
}
