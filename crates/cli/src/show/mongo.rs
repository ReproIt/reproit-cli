//! `MongoDB` commands and reply documents as relaxed extended JSON.

use std::collections::HashSet;

use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Document};
use reproit_engine::Redactor;
use reproit_engine::wire::bytes::readable;
use serde_json::Value;

/// Session and cluster fields, which say nothing about the data.
const NOISE: &[&str] = &["$clusterTime", "operationTime", "lsid"];

/// A command, or a reply: the proxy records a reply without its message header.
pub fn document(bytes: &[u8]) -> Option<Value> {
    let mut doc = Document::try_from(reproit_proxy::mongo_bson::raw(bytes).ok()?).ok()?;
    for name in NOISE {
        doc.remove(name);
    }
    doc.iter_mut().for_each(|(_, value)| plain_bytes(value));
    Some(Bson::Document(doc).into_relaxed_extjson())
}

/// Writes generic bytes as text or hex, because no rule can read the base64 of extended JSON.
fn plain_bytes(value: &mut Bson) {
    match value {
        Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes }) => {
            let text = readable(bytes).as_str().unwrap_or_default().to_owned();
            *value = Bson::Document(bson::doc! {"$binary": text});
        }
        Bson::Array(items) => items.iter_mut().for_each(plain_bytes),
        Bson::Document(doc) => doc.iter_mut().for_each(|(_, value)| plain_bytes(value)),
        _ => {}
    }
}

/// The names that a command gives to a secret field: `{"$project": {"p": "$password"}}`, or to an
/// expression that reads one: `{"filter": {"$expr": {"$eq": ["$password", "x"]}}}`.
pub fn aliases(command: &Value, redactor: &Redactor) -> HashSet<String> {
    let mut out = HashSet::new();
    find_aliases(command, redactor, &mut out);
    out
}

fn find_aliases(value: &Value, redactor: &Redactor, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (name, value) in map {
                if !name.starts_with('$') && reads_secret(value, redactor) {
                    out.insert(name.clone());
                }
                find_aliases(value, redactor, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| find_aliases(item, redactor, out)),
        _ => {}
    }
}

/// True for an expression that holds the path of a secret field, such as `$user.password`.
fn reads_secret(value: &Value, redactor: &Redactor) -> bool {
    match value {
        Value::String(text) => text.strip_prefix('$').is_some_and(|path| redactor.blocks(path)),
        Value::Array(items) => items.iter().any(|item| reads_secret(item, redactor)),
        Value::Object(map) => {
            map.iter().any(|(name, v)| name.starts_with('$') && reads_secret(v, redactor))
        }
        _ => false,
    }
}
