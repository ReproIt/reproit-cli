//! The fields of a JSON value whose names block their values.

use serde_json::Value;

use super::cookie::{cookie_field, is_cookie_field};
use super::field_form;
use crate::wire::http::{edit_pairs, percent_decode};

pub(super) fn is_blocked_field(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    fields.iter().any(|f| form.contains(f.as_str()))
}

/// `pairs` with the value of each blocked name rewritten by `with`. Names match percent decoded.
/// Every other byte stays.
pub(super) fn mask_pairs(
    fields: &[String],
    pairs: &str,
    mut with: impl FnMut(&str) -> String,
) -> String {
    edit_pairs(pairs, |name, value| match value {
        Some(value)
            if !value.is_empty() && is_blocked_field(fields, &percent_decode(name, true)) =>
        {
            format!("{name}={}", with(value))
        }
        Some(value) => format!("{name}={value}"),
        None => name.to_owned(),
    })
}

/// True for a number whose name only mentions a token, such as `token_count` or `token_version`:
/// it counts or describes one. A name that ends in `token` can hold a one-time code, so its number
/// stays a secret, as does one that a field of the user blocks, also a `token` of the user.
pub(super) fn counts_tokens(fields: &[String], name: &str) -> bool {
    let form = field_form(name);
    !form.ends_with("token") && fields.iter().filter(|f| form.contains(f.as_str())).eq(["token"])
}

/// Calls `with` on each secret inside the list or object of a blocked field. The field goes whole,
/// but the app uses the values one by one.
fn list_secrets(fields: &[String], value: &mut Value, with: &mut impl FnMut(&str) -> String) {
    let Value::Array(items) = value else {
        blocked_fields(fields, &mut value.clone(), with);
        return;
    };
    for item in items {
        match item {
            Value::String(text) if !text.is_empty() => drop(with(text)),
            Value::Number(number) => drop(with(&number.to_string())),
            item => list_secrets(fields, item, with),
        }
    }
}

pub(super) fn describes_token(fields: &[String], name: &str, value: &Value) -> bool {
    value.is_number() && counts_tokens(fields, name)
}

/// Rewrites blocked JSON fields in place with `with`. Returns whether anything changed.
pub(super) fn blocked_fields(
    fields: &[String],
    value: &mut Value,
    with: &mut impl FnMut(&str) -> String,
) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, value) in map.iter_mut() {
                if is_cookie_field(key) {
                    changed |= cookie_field(key, value, with);
                } else if !is_blocked_field(fields, key) {
                    changed |= blocked_fields(fields, value, with);
                } else if !value.is_null()
                    && value.as_str() != Some("")
                    && !describes_token(fields, key, value)
                {
                    list_secrets(fields, value, with);
                    let secret = value.as_str().map_or_else(|| value.to_string(), Into::into);
                    *value = Value::String(with(&secret));
                    changed = true;
                }
            }
            changed
        }
        Value::Array(items) => {
            items.iter_mut().fold(false, |acc, v| blocked_fields(fields, v, with) | acc)
        }
        _ => false,
    }
}
