//! Blocked header values and the cookie fields of JSON, such as the headers in a queue event.

use serde_json::Value;

use super::field_form;
use crate::wire::json::strings_mut;

/// Exact names, so that a setting such as `cookieConsent` stays.
const COOKIE_FIELDS: &[&str] = &["cookie", "cookies", "setcookie"];

/// The value of a blocked header with each secret part rewritten by `with`: cookie values, the
/// first pair of a `set-cookie`, the credential after an auth scheme, or else the whole value.
pub(super) fn blocked_header(
    name: &str,
    value: &str,
    with: &mut impl FnMut(&str) -> String,
) -> String {
    match name {
        "cookie" => value.split(';').map(|p| cookie(p, with)).collect::<Vec<_>>().join(";"),
        "set-cookie" => match value.split_once(';') {
            Some((pair, attrs)) => format!("{};{attrs}", cookie(pair, with)),
            None => cookie(value, with),
        },
        _ => match value.split_once(' ') {
            Some((scheme, cred))
                if scheme.bytes().all(|b| b.is_ascii_alphabetic()) && !cred.trim().is_empty() =>
            {
                format!("{scheme} {}", with(cred.trim()))
            }
            _ => with(value),
        },
    }
}

fn cookie(pair: &str, with: &mut impl FnMut(&str) -> String) -> String {
    match pair.split_once('=') {
        Some((name, value)) if !value.trim().is_empty() => format!("{name}={}", with(value.trim())),
        _ => pair.to_owned(),
    }
}

pub(super) fn is_cookie_field(name: &str) -> bool {
    COOKIE_FIELDS.contains(&field_form(name).as_str())
}

/// Rewrites the value of a cookie field: header text, a list of it, or values by cookie name.
/// Returns whether anything changed.
pub(super) fn cookie_field(
    name: &str,
    value: &mut Value,
    with: &mut impl FnMut(&str) -> String,
) -> bool {
    match value {
        Value::String(text) if text.trim().is_empty() => false,
        Value::String(text) => {
            let header = if field_form(name) == "setcookie" { "set-cookie" } else { "cookie" };
            let clean =
                if text.contains('=') { blocked_header(header, text, with) } else { with(text) };
            let changed = clean != *text;
            *text = clean;
            changed
        }
        Value::Array(items) => {
            items.iter_mut().fold(false, |acc, item| cookie_field(name, item, with) | acc)
        }
        _ => {
            let mut changed = false;
            strings_mut(value, &mut |text| {
                if !text.is_empty() {
                    *text = with(text);
                    changed = true;
                }
            });
            changed
        }
    }
}
