//! Edits of JSON text in place. An app can use or forward a text that holds JSON as it is, so every
//! byte outside an edited value stays: the order of the names, the spaces, and the escapes.

use std::collections::HashMap;

use serde_json::Value;

pub enum Scalar<'a> {
    Text(&'a str),
    Number(&'a str),
}

/// One value in a JSON text. The end of an object is found only when it is asked for, because a walk
/// meets each nested one again.
pub struct Raw<'a> {
    text: &'a str,
    from: usize,
}

impl<'a> Raw<'a> {
    #[must_use]
    pub fn first(&self) -> u8 {
        self.text.as_bytes()[self.from]
    }

    #[must_use]
    pub fn is_container(&self) -> bool {
        matches!(self.first(), b'{' | b'[')
    }

    #[must_use]
    pub fn text(&self) -> &'a str {
        &self.text[self.from..value_end(self.text, self.from)]
    }
}

/// Where a value of a JSON text is.
pub struct Place<'a> {
    /// The names of the fields around it, the nearest last. A list passes on the name of its field.
    pub names: &'a [String],
    pub in_list: bool,
    /// True for the name of a field, which goes through an edit too.
    pub is_name: bool,
}

impl Place<'_> {
    /// The name of the field that holds this value itself.
    #[must_use]
    pub fn field(&self) -> Option<&str> {
        self.names.last().filter(|_| !self.in_list && !self.is_name).map(String::as_str)
    }
}

/// Runs `edit` on each string and number of the JSON object or list in `text`, with the name of its
/// field, and writes only the changed ones again, as strings. Returns `None` when `text` is no
/// object or list.
pub fn edit_scalars(
    text: &str,
    mut edit: impl FnMut(Option<&str>, Scalar) -> Option<String>,
) -> Option<String> {
    edit_values(text, |place, raw| {
        let name = place.field();
        let changed = match raw.first() {
            b'"' => edit(name, Scalar::Text(&serde_json::from_str::<String>(raw.text()).ok()?)),
            b'-' | b'0'..=b'9' => edit(name, Scalar::Number(raw.text())),
            _ => None,
        };
        changed.map(|changed| requote(raw.text(), &changed))
    })
}

/// Runs `edit` on the JSON text of each value of the object or list in `text`. `Some` replaces that
/// text. `None` keeps it, and the walk goes on inside it.
pub fn edit_values(
    text: &str,
    mut edit: impl FnMut(&Place, &Raw) -> Option<String>,
) -> Option<String> {
    if !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    // The walk below relies on valid JSON.
    serde_json::from_str::<Value>(text).ok()?;
    let bytes = text.as_bytes();
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    let mut names: Vec<String> = Vec::new();
    // Whether each open value is a list, and how many names are around it.
    let mut open: Vec<(bool, usize)> = Vec::new();
    let mut is_name = false;
    while let Some(&byte) = bytes.get(at) {
        let from = at;
        at += 1;
        let (in_list, around) = open.last().copied().unwrap_or((true, 0));
        match byte {
            b',' => {
                names.truncate(around);
                is_name = !in_list;
            }
            b'}' | b']' => drop(open.pop()),
            b'"' | b'-' | b'0'..=b'9' | b'{' | b'[' | b't' | b'f' | b'n' => {
                let raw = Raw { text, from };
                let changed = edit(&Place { names: &names, in_list, is_name }, &raw);
                if is_name {
                    names.push(serde_json::from_str(raw.text()).unwrap_or_default());
                }
                if changed.is_none() && raw.is_container() {
                    open.push((byte == b'[', names.len()));
                    is_name = byte == b'{';
                    continue;
                }
                is_name = false;
                at = value_end(text, from);
                if let Some(changed) = changed {
                    out += &text[copied..from];
                    out += &changed;
                    copied = at;
                }
            }
            _ => {}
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
#[must_use]
pub fn requote(raw: &str, changed: &str) -> String {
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

/// Calls `f` on each value in `value` that holds no other value.
pub fn scalars_mut(value: &mut Value, f: &mut impl FnMut(&mut Value)) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| scalars_mut(item, f)),
        Value::Object(map) => map.values_mut().for_each(|item| scalars_mut(item, f)),
        scalar => f(scalar),
    }
}

/// Calls `f` on each string in `value`, but not on object keys.
pub fn strings_mut(value: &mut Value, f: &mut impl FnMut(&mut String)) {
    scalars_mut(value, &mut |scalar| {
        if let Value::String(text) = scalar {
            f(text);
        }
    });
}
