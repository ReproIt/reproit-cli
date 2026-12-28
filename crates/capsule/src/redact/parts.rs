//! The parts of a call or a value that a rule can rewrite.

use reproit_record::{Body, Call};
use serde_json::Value;

/// Calls `text` on the SQL and `body` on the bodies, params, and args of a call. HTTP headers,
/// URLs, and MongoDB commands are not parts: each caller treats them itself.
pub(super) fn each_part(
    call: &mut Call,
    text: &mut impl FnMut(&mut String),
    body: &mut impl FnMut(&mut Body),
) {
    match call {
        Call::Http { body: b, .. } => body(b),
        Call::Mongo { .. } => {}
        Call::Postgres { steps } => {
            for step in steps {
                text(&mut step.sql);
                step.params.iter_mut().flatten().for_each(&mut *body);
            }
        }
        Call::Redis { args } => args.iter_mut().for_each(body),
        Call::Mysql { sql, params, .. } => {
            text(sql);
            params.iter_mut().flatten().for_each(body);
        }
        Call::Mssql { sql, params, .. } => {
            text(sql);
            params.iter_mut().filter_map(|p| p.value.as_mut()).for_each(body);
        }
        Call::Nats { subject, payload: b, .. } => {
            text(subject);
            body(b);
        }
        Call::Amqp { exchange, routing_key, body: b, .. } => {
            text(exchange);
            text(routing_key);
            body(b);
        }
        Call::Kafka { records } => {
            for record in records {
                text(&mut record.topic);
                record.key.iter_mut().chain(&mut record.value).for_each(&mut *body);
            }
        }
    }
}

/// The header lists of a call: one for HTTP, NATS, and AMQP, one per record for Kafka.
pub(super) fn call_headers(call: &mut Call) -> Vec<&mut Vec<(String, String)>> {
    match call {
        Call::Http { headers, .. } | Call::Nats { headers, .. } | Call::Amqp { headers, .. } => {
            vec![headers]
        }
        Call::Kafka { records } => records.iter_mut().map(|r| &mut r.headers).collect(),
        Call::Postgres { .. }
        | Call::Redis { .. }
        | Call::Mysql { .. }
        | Call::Mongo { .. }
        | Call::Mssql { .. } => Vec::new(),
    }
}

/// Calls `f` on every string in `value`, but not on object keys.
pub(super) fn strings_mut(value: &mut Value, f: &mut impl FnMut(&mut String)) {
    match value {
        Value::String(text) => f(text),
        Value::Array(items) => items.iter_mut().for_each(|v| strings_mut(v, f)),
        Value::Object(map) => map.values_mut().for_each(|v| strings_mut(v, f)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Runs `change` on the object or list that `text` holds as JSON, as the body of a queue record
/// does, and writes it back when `change` says that it changed.
pub(super) fn in_json_text(text: &mut String, change: impl FnOnce(&mut Value) -> bool) -> bool {
    if !text.trim_start().starts_with(['{', '[']) {
        return false;
    }
    let Ok(mut inner) = serde_json::from_str::<Value>(text) else { return false };
    let changed = change(&mut inner);
    if changed {
        *text = inner.to_string();
    }
    changed
}
