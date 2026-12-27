//! The text form of the capture view. Each value is JSON on one line, so a line break in a
//! recorded value cannot forge a row.

use serde_json::Value;
use time::OffsetDateTime;

/// The text for `reproit show <id>`.
pub fn render(view: &Value) -> String {
    let (request, outcome) = (&view["request"], &view["outcome"]);
    let name = view["name"].as_str().map_or(String::new(), |name| format!(" {name}"));
    let mut out = vec![format!(
        "{}{name} ({}, from the {})\nrequest: {} {}",
        plain(&view["id"]),
        plain(&view["kind"]),
        plain(&view["source"]),
        plain(&request["method"]),
        line(&request["target"]),
    )];
    for (name, field) in [("recorded at", "recorded_at_ms"), ("clock", "first_clock_ms")] {
        out.extend(view[field].as_f64().and_then(iso).map(|time| format!("{name}: {time}")));
    }
    out.extend(headers(&request["headers"]));
    field(&mut out, "  ", "body", &request["body"]);
    let error = &outcome["error"];
    let error = if error.is_null() {
        String::new()
    } else {
        format!(": {}: {}", line(&error["kind"]), line(&error["message"]))
    };
    out.push(format!("outcome: status {}{error}", outcome["status"]));
    field(&mut out, "  ", "at", &error_frame(outcome));
    field(&mut out, "  ", "response", &outcome["response"]["body"]);
    for name in ["verify_auth", "recorded_values", "answers"] {
        field(&mut out, "", name, &view[name]);
    }
    let calls = view["calls"].as_array().map(Vec::as_slice).unwrap_or_default();
    out.push(format!("calls: {}", view["call_count"]));
    for call in calls {
        let startup = if call["phase"] == "startup" { " (startup)" } else { "" };
        out.push(format!("{}. {}{startup}", call["n"], plain(&call["key"])));
        render_call(&mut out, &call["call"]);
        render_reply(&mut out, &call["reply"]);
    }
    if view["call_count"].as_u64() > Some(calls.len() as u64) {
        out.push(format!("only the first {} calls are shown, use --full", calls.len()));
    }
    out.join("\n")
}

/// Unix milliseconds as UTC in ISO 8601, or `None` outside the years 1970 to 9999.
#[allow(clippy::cast_possible_truncation)] // A cast past the range saturates.
fn iso(ms: f64) -> Option<String> {
    let nanos = (ms as i128).checked_mul(1_000_000)?;
    let at = OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    let (date, time) = (at.date(), at.time());
    Some(format!(
        "{date}T{:02}:{:02}:{:02}.{:03}Z",
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond()
    ))
}

fn error_frame(outcome: &Value) -> Value {
    outcome["error"]["frame"].clone()
}

/// Text without quotes, for values that `reproit` made.
fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// Recorded text without quotes, on one line.
fn line(value: &Value) -> String {
    plain(value).replace('\n', "\\n")
}

fn headers(list: &Value) -> Vec<String> {
    let pairs = list.as_array().into_iter().flatten();
    pairs.map(|pair| format!("  {}: {}", line(&pair[0]), line(&pair[1]))).collect()
}

fn field(out: &mut Vec<String>, indent: &str, name: &str, value: &Value) {
    let empty = match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    if !empty {
        out.push(format!("{indent}{name}: {value}"));
    }
}

fn render_call(out: &mut Vec<String>, call: &Value) {
    for statement in call["statements"].as_array().into_iter().flatten() {
        out.push(format!("   sql: {}", line(&statement["sql"])));
        field(out, "   ", "params", &statement["params"]);
    }
    if call.get("url").is_some() {
        out.push(format!("   {} {}", line(&call["method"]), line(&call["url"])));
    }
    let names = ["args", "db", "document", "subject", "exchange", "routing_key", "records"];
    for name in names.iter().chain(&["payload", "body"]) {
        field(out, "   ", name, &call[*name]);
    }
}

fn render_reply(out: &mut Vec<String>, reply: &Value) {
    for result in reply["results"].as_array().into_iter().flatten() {
        if result.get("columns").is_some() {
            let rows = result["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
            out.push(format!("   -> {} rows, columns {}", result["row_count"], result["columns"]));
            out.extend(rows.iter().map(|row| format!("      {row}")));
            if result["row_count"].as_u64() > Some(rows.len() as u64) {
                out.push(format!("      only the first {} rows are shown, use --full", rows.len()));
            }
        } else {
            field(out, "   -> ", "command", &result["command"]);
            field(out, "   -> ", "affected_rows", &result["affected_rows"]);
        }
    }
    // A Redis null is a reply, so it is shown.
    if let Some(value) = reply.get("value") {
        out.push(format!("   -> {value}"));
    }
    let names = ["status", "body", "document", "payload", "prepared", "undecoded_bytes", "error"];
    for name in names.iter().chain(&["note"]) {
        field(out, "   -> ", name, &reply[*name]);
    }
}
