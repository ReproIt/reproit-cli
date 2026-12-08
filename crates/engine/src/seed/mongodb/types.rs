//! The BSON types of an answer (decision 311). MongoDB matches a value only
//! with a stored value of the same type class: a string never matches an
//! `ObjectId`, and all numbers match each other. So each field of an answered
//! document keeps a class that the capture recorded for that field.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::Capture;
use serde_json::Value;

use super::{Namespace, command, filters, is_whole, items, masked, ordered_keys};
use crate::redact::is_masked;

/// The server stops nesting at 100 levels.
const DEPTH: usize = 100;
const DOCUMENT: &str = "a document";

/// The class names of each field path of one collection.
type Types = BTreeMap<String, BTreeSet<&'static str>>;

/// The first field of an answered document whose class the recorded calls
/// of `ns` never held for it: in an equality filter (a value, `$eq`, or
/// `$in`), an inserted document, or a document that a read returned.
pub(super) fn mismatch(capture: &Capture, ns: &Namespace, documents: &[Value]) -> Option<String> {
    let mut held = Types::new();
    let effects = capture.operations().flat_map(|op| &op.effects);
    for effect in effects.filter(|effect| !effect.is_answer()) {
        let Some(command) = command(&effect.call).filter(|c| c.ns.as_ref() == Some(ns)) else {
            continue;
        };
        for filter in filters(&command).into_iter().filter_map(Value::as_object) {
            for name in ordered_keys(filter)
                .into_iter()
                .filter(|n| !n.starts_with('$'))
            {
                let value = &filter[name];
                let one = std::slice::from_ref(value.get("$eq").unwrap_or(value));
                let values = value.get("$in").map_or(one, items).iter();
                held.entry(name.clone())
                    .or_default()
                    .extend(values.filter_map(class));
            }
        }
        let (body, reply) = (command.body, &effect.result()["ok"]["reply"]);
        // Other aggregate stages compute their documents.
        let whole = items(&body["pipeline"]).iter().all(is_whole);
        let batches = [
            &reply["cursor"]["firstBatch"],
            &reply["cursor"]["nextBatch"],
        ];
        let documents = batches
            .into_iter()
            .filter(|_| whole)
            .chain([&body["documents"]]);
        for document in documents.flat_map(items).chain([&reply["value"]]) {
            add(&mut held, "", document, 0);
        }
    }
    documents.iter().enumerate().find_map(|(at, document)| {
        let mut answered = Types::new();
        add(&mut answered, "", document, 0);
        answered.into_iter().find_map(|(path, classes)| {
            let held = held.get(&path)?;
            let class = classes.into_iter().find(|class| !held.contains(class))?;
            let held = held.iter().copied().collect::<Vec<_>>().join(" or ");
            Some(format!(
                "document {at}: {path} is {class}, but the capture holds it as {held} in {}.{}, \
                 and MongoDB matches no value of another type. Write it as MongoDB stores it, \
                 in Extended JSON such as {{\"$oid\": \"<hex>\"}} or {{\"$date\": \"<time>\"}}",
                ns.0, ns.1
            ))
        })
    })
}

/// The class of each field by its dotted path, also in nested documents.
fn add(types: &mut Types, prefix: &str, document: &Value, depth: usize) {
    let Some(fields) = document.as_object().filter(|_| depth <= DEPTH) else {
        return;
    };
    for name in ordered_keys(fields) {
        let (path, value) = (format!("{prefix}{name}"), &fields[name]);
        let Some(class) = class(value) else {
            continue;
        };
        if class == DOCUMENT {
            add(types, &format!("{path}."), value, depth + 1);
        }
        types.entry(path).or_default().insert(class);
    }
}

/// The type class of MongoDB's comparison order. None for null, which also
/// matches a missing field, an array, which matches by its items, a mask,
/// which hides the type, and an operator.
fn class(value: &Value) -> Option<&'static str> {
    let first = value
        .as_object()
        .and_then(|f| ordered_keys(f).first().map(|k| k.as_str()));
    let wrapper = first.filter(|key| key.starts_with('$'));
    match (value, wrapper) {
        (Value::Null | Value::Array(_), _) => None,
        (Value::Bool(_), _) => Some("a boolean"),
        (Value::Number(_), _) => Some("a number"),
        (Value::String(text), _) => (!is_masked(text)).then_some("a string"),
        (_, Some(_)) if masked(value).is_some() => None,
        (_, Some("$oid")) => Some("an ObjectId"),
        (_, Some("$date")) => Some("a date"),
        (_, Some("$numberInt" | "$numberLong" | "$numberDouble" | "$numberDecimal")) => {
            Some("a number")
        }
        (_, Some("$binary" | "$uuid")) => Some("binary data"),
        (_, Some("$timestamp")) => Some("a timestamp"),
        (_, Some("$regularExpression")) => Some("a regular expression"),
        (_, Some("$symbol")) => Some("a string"),
        (_, Some("$ref" | "$id" | "$db") | None) => Some(DOCUMENT),
        (_, Some(_)) => None,
    }
}
