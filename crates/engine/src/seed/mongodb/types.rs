//! The BSON types of an answer (decision 311). MongoDB matches a value only
//! with a stored value of the same type class: a string never matches an
//! `ObjectId`, and all numbers match each other.

use super::{Command, Documents, Namespace, filters, items, masked, ordered_keys};
use serde_json::Value;

use crate::redact::is_masked;

/// The server stops nesting at 100 levels.
const DEPTH: usize = 100;
const DOCUMENT: &str = "a document";

/// The class names of each field path of one collection.
pub(super) type Types =
    std::collections::BTreeMap<String, std::collections::BTreeSet<&'static str>>;

impl Documents {
    /// Keeps the classes of a recorded call: in equality filters (a value,
    /// `$eq`, or `$in`), inserted documents, and a `findAndModify` value. A
    /// cursor batch keeps its classes in `batch`.
    pub(super) fn typed(&mut self, command: &Command, result: &Value) {
        let Some(ns) = &command.ns else { return };
        let held = self.types.entry(ns.clone()).or_default();
        for filter in filters(command).into_iter().filter_map(Value::as_object) {
            for (name, value) in filter.iter().filter(|(name, _)| !name.starts_with('$')) {
                let one = std::slice::from_ref(value.get("$eq").unwrap_or(value));
                let values = value.get("$in").map_or(one, items).iter();
                held.entry(name.clone())
                    .or_default()
                    .extend(values.filter_map(class));
            }
        }
        let value = &result["ok"]["reply"]["value"];
        for document in items(&command.body["documents"]).iter().chain([value]) {
            add(held, "", document, 0);
        }
    }
}

/// The first field of an answered document with a class that the capture
/// never held for that field of `ns`, as a reason.
pub(super) fn mismatch(documents: &Documents, ns: &Namespace, answer: &[Value]) -> Option<String> {
    let held = documents.types.get(ns)?;
    answer.iter().enumerate().find_map(|(at, document)| {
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
pub(super) fn add(types: &mut Types, prefix: &str, document: &Value, depth: usize) {
    let fields = document
        .as_object()
        .filter(|_| depth <= DEPTH)
        .into_iter()
        .flatten();
    for (name, value) in fields.filter(|(name, _)| *name != "$keys") {
        let (path, Some(class)) = (format!("{prefix}{name}"), class(value)) else {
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
        (Value::Object(_), Some(_)) if masked(value).is_some() => None,
        (Value::String(text), _) => (!is_masked(text)).then_some("a string"),
        (Value::Bool(_), _) => Some("a boolean"),
        (Value::Number(_), _)
        | (_, Some("$numberInt" | "$numberLong" | "$numberDouble" | "$numberDecimal")) => {
            Some("a number")
        }
        (_, Some("$symbol")) => Some("a string"),
        (_, Some("$oid")) => Some("an ObjectId"),
        (_, Some("$date")) => Some("a date"),
        (_, Some("$binary" | "$uuid")) => Some("binary data"),
        (_, Some("$timestamp")) => Some("a timestamp"),
        (_, Some("$regularExpression")) => Some("a regular expression"),
        (_, Some("$ref" | "$id" | "$db") | None) => Some(DOCUMENT),
        (_, Some(_)) => None,
    }
}
