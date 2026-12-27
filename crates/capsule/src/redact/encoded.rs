//! The other forms of a secret: an app that got it in JSON can send it in a URL, or the other way.

use std::collections::BTreeSet;
use std::fmt::Write;

/// The punctuation that a percent encoder keeps: all of it is encoded in a strict form body,
/// JavaScript keeps the first set, and Python keeps a slash.
const KEPT: [&str; 3] = ["", "!'()*", "/"];

/// Each form of `secret` that differs from it: in JSON, in JSON inside JSON, and percent encoded.
pub(super) fn encodings(secret: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if secret.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b)) {
        return out;
    }
    let json = json_inner(secret);
    out.insert(json_inner(&json));
    out.insert(json);
    for kept in KEPT {
        let upper = percent(secret, kept);
        // Only the digits after a `%` change their case.
        let lower = percent_lower(&upper);
        out.extend([upper.replace("%20", "+"), lower.replace("%20", "+"), upper, lower]);
    }
    out.remove(secret);
    out
}

/// `text` as it stands between the quotes of a JSON string.
fn json_inner(text: &str) -> String {
    let quoted = serde_json::Value::from(text).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

fn percent(text: &str, kept: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || [b"-_.~", kept.as_bytes()].concat().contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

fn percent_lower(encoded: &str) -> String {
    let mut parts = encoded.split('%');
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |out, part| out + "%" + &part[..2].to_lowercase() + &part[2..])
}
