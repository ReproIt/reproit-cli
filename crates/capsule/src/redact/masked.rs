//! The names of the values that redaction changed in what a replayed app gets. A verdict that such
//! a value can explain is no verdict, and the message must name it. A value is never returned.

use std::collections::BTreeSet;

use reproit_record::{Capture, Reply};
use serde_json::Value;

use super::{HEADERS, is_redacted};
use crate::wire::http::{BodyKind, body_kind, percent_decode};

/// The longest name that a message prints.
const MAX_NAME_CHARS: usize = 80;
/// The most names that are collected.
const MAX_NAMES: usize = 100;

/// Where the app gets changed values, such as ``body field `secretPath` ``, in a fixed order.
/// Empty when the app gets what production got. Database replies are never changed.
#[must_use]
pub fn masked_fields(capture: &Capture) -> Vec<String> {
    let mut found = Names::default();
    let (headers, body) = capture.inbound();
    found.headers("header", headers);
    found.target(&capture.request.target);
    found.body("body field", "the request body", headers, body.as_text());
    for claims in &capture.ticks.auth {
        found.json("verify_auth claim", "", claims);
    }
    for (name, values) in capture.ticks.app_values() {
        let marked = values.iter().any(|value| is_redacted(&value.to_string()));
        if marked {
            found.add("recorded value", name);
        }
    }
    let effects = capture.effects.iter().chain(&capture.boot).chain(&capture.support);
    for effect in effects {
        if let Reply::Http { headers, body, .. } = &effect.reply {
            found.headers("reply header", headers);
            found.body("reply field", "a reply body", headers, body.as_text());
        }
    }
    found.0.into_iter().collect()
}

/// [`masked_fields`] without the built-in credential headers, such as `authorization`. An app
/// reads them to check who asks, and a `401` or a `403` shows when that check fails.
#[must_use]
pub fn masked_beyond_credentials(capture: &Capture) -> Vec<String> {
    let credential = |field: &String| {
        let header =
            field.strip_prefix("header `").or_else(|| field.strip_prefix("reply header `"));
        header.and_then(|rest| rest.strip_suffix('`')).is_some_and(|name| HEADERS.contains(&name))
    };
    let mut names = masked_fields(capture);
    names.retain(|field| !credential(field));
    names
}

#[derive(Default)]
struct Names(BTreeSet<String>);

impl Names {
    fn add(&mut self, place: &str, name: &str) {
        if self.0.len() >= MAX_NAMES {
            return;
        }
        let name: String = name.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
        // A name can be a secret itself, as the key of an object can.
        let shown = if is_redacted(&name) { "a masked name" } else { &name };
        self.0.insert(format!("{place} `{shown}`"));
    }

    fn whole(&mut self, what: &str) {
        self.0.insert(what.to_owned());
    }

    fn headers(&mut self, place: &str, headers: &[(String, String)]) {
        for (name, _) in headers.iter().filter(|(_, value)| is_redacted(value)) {
            self.add(place, &name.to_ascii_lowercase());
        }
    }

    fn pairs(&mut self, place: &str, other: &str, text: &str) {
        for pair in text.split('&').filter(|pair| is_redacted(pair)) {
            match pair.split_once('=') {
                Some((name, value)) if is_redacted(value) => {
                    self.add(place, &percent_decode(name, true));
                }
                _ => self.whole(other),
            }
        }
    }

    fn target(&mut self, target: &str) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if is_redacted(path) {
            self.whole("the request path");
        }
        self.pairs("query field", "the query", query);
    }

    fn body(&mut self, place: &str, whole: &str, headers: &[(String, String)], body: Option<&str>) {
        let Some(text) = body.filter(|text| is_redacted(text)) else { return };
        match serde_json::from_str::<Value>(text) {
            Ok(value) => self.json(place, "", &value),
            Err(_) if body_kind(headers) == BodyKind::Form => self.pairs(place, whole, text),
            Err(_) => self.whole(whole),
        }
    }

    fn json(&mut self, place: &str, path: &str, value: &Value) {
        match value {
            Value::Object(map) => {
                for (name, value) in map {
                    let path =
                        if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                    self.json(place, &path, value);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.json(place, path, item)),
            Value::String(text) if is_redacted(text) => {
                self.add(place, if path.is_empty() { "(all of it)" } else { path });
            }
            _ => {}
        }
    }
}
