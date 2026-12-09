//! `reproit mcp`: the same operations as the CLI for agents, as a Model
//! Context Protocol server on stdio (JSON-RPC 2.0, one message per line).
//! Tools: bugs, get, fix (with `--set` values), keep (with port edits),
//! check, and remove. Every tool returns the JSON the CLI prints with
//! `--json`.

use std::io::{BufRead, Read, Write};
use std::process::ExitCode;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::app::ReplayFlags;
use crate::commands::port::Edits;
use crate::commands::{bugs, check, fix, keep, port, remove};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;
use reproit_engine::buffer::rules_redactor;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// One request line. A larger line is rejected.
const LINE_BYTES: usize = 1024 * 1024;

/// The tools as `tools/list` returns them, in a short form: `schema` is the
/// input schema of type object, `ID` is the schema of an ID, `STR` of a
/// string, and `STRS` of a string array.
const TOOLS: &str = r#"[
  {"name": "bugs",
   "description":
     "List failure groups, newest first, or with captures each capture in the sink.",
   "schema": {"required": [], "properties": {"captures": {"type": "boolean"},
     "label": {"type": "string", "enum": ["failure", "success"]}}}},
  {"name": "get", "description": "Read one capture or kept check.",
   "schema": {"required": ["id"], "properties": {"id": "ID"}}},
  {"name": "fix",
   "description":
     "Replay a capture, with set as in keep, and diff it with a success. An identity: diff only.",
   "schema": {"required": ["id"], "properties": {"id": "ID", "set": "STRS",
     "no_replay": {"type": "boolean"}}}},
  {"name": "keep",
   "description":
     "Keep a capture as a check. routes or set port it. expect a status, expect_failure a failure.",
   "schema": {"required": ["id"], "properties": {"id": "ID", "routes": "STRS", "set": "STRS",
     "expect_failure": {"type": "boolean"}, "expect": {"type": "integer"}}}},
  {"name": "check", "description": "Replay kept checks (or the given IDs) and compare outcomes.",
   "schema": {"required": [], "properties": {"ids": "STRS"}}},
  {"name": "remove", "description": "Remove a kept check (needs a reason) or a raw capture.",
   "schema": {"required": ["id"], "properties": {"id": "ID", "reason": "STR"}}}
]"#;

pub fn run() -> Result<ExitCode, CliError> {
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        let mut limited = std::io::stdin().lock().take(LINE_BYTES as u64 + 1);
        let read = limited.read_line(&mut line);
        if read.map_err(|e| CliError::io("stdin", &e))? == 0 {
            return Ok(ExitCode::SUCCESS);
        }
        let reply = if line.len() > LINE_BYTES {
            Some(error_reply(&Value::Null, -32600, "request is too large"))
        } else {
            match serde_json::from_str::<Value>(&line) {
                Ok(request) => handle(&request),
                Err(e) => Some(error_reply(&Value::Null, -32700, &e.to_string())),
            }
        };
        if let Some(reply) = reply {
            let written = writeln!(stdout, "{reply}").and_then(|()| stdout.flush());
            // A client that closes stdout has ended the session (decision 324).
            match written {
                Err(e) if crate::stdout::is_closed(&e) => return Ok(ExitCode::SUCCESS),
                written => written.map_err(|e| CliError::io("stdout", &e))?,
            }
        }
    }
}

fn handle(request: &Value) -> Option<Value> {
    let id = request.get("id")?.clone();
    let method = request["method"].as_str().unwrap_or_default();
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "reproit", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = request["params"]["name"].as_str().unwrap_or_default();
            let called = call(name, &request["params"]["arguments"]);
            let is_error = called.is_err();
            let error = |error: CliError| json!({ "error": error.masked().to_string() });
            let value = called.unwrap_or_else(error);
            let text = serde_json::to_string_pretty(&value).unwrap_or_default();
            json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
        }
        _ => {
            let message = format!("unknown method {method}");
            return Some(error_reply(&id, -32601, &message));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// `TOOLS` with its short forms written out.
fn tools() -> Value {
    let id = r#"{"type": "string", "description": "Capture or kept check ID"}"#;
    let text = TOOLS
        .replace(r#""schema": {"#, r#""inputSchema": {"type": "object", "#)
        .replace(r#""ID""#, id)
        .replace(r#""STRS""#, r#"{"type": "array", "items": "STR"}"#)
        .replace(r#""STR""#, r#"{"type": "string"}"#);
    serde_json::from_str(&text).expect("TOOLS is valid JSON")
}

/// The arguments of `get`, `fix`, and `keep`.
#[derive(Deserialize)]
struct Capture {
    id: String,
    #[serde(default)]
    set: Vec<String>,
    #[serde(default)]
    no_replay: bool,
    #[serde(default)]
    routes: Vec<String>,
    #[serde(default)]
    expect_failure: bool,
    #[serde(default)]
    expect: Option<u16>,
}

/// A tool's arguments, in the shape of the matching command's arguments.
fn parse<T: DeserializeOwned>(arguments: &Value) -> Result<T, CliError> {
    let object = Value::Object(arguments.as_object().cloned().unwrap_or_default());
    T::deserialize(object).map_err(|e| CliError::Usage(format!("arguments: {e}")))
}

fn call(name: &str, arguments: &Value) -> Result<Value, CliError> {
    let project = &Project::find()?;
    // Each tool that replays builds the app first, like the CLI without flags.
    let no_build = !matches!(name, "fix" | "check" | "keep");
    let flags = ReplayFlags {
        no_build,
        ..ReplayFlags::default()
    };
    let mut replay = flags.prepare(project)?;
    Ok(match name {
        "bugs" => {
            let args: bugs::Args = parse(arguments)?;
            // The same value as `bugs --json`. The CLI names each capture
            // that cannot be read (decision 302).
            if args.captures {
                json!(bugs::rows(project, &args)?.0)
            } else {
                json!(bugs::groups(project)?.0)
            }
        }
        "get" => {
            let mut capture = json!(sink::load(project, &parse::<Capture>(arguments)?.id)?.0);
            // The operations hold the capture values. IDs and times stay (decision 241).
            for part in ["startup", "prefix", "target", "children"] {
                if let Some(value) = capture.get_mut(part) {
                    rules_redactor().mask_output(value);
                }
            }
            capture
        }
        "fix" => {
            let capture: Capture = parse(arguments)?;
            if capture.no_replay || fix::is_identity(&capture.id) {
                json!(fix::diff(project, &capture.id)?)
            } else {
                let args = fix::Args {
                    id: capture.id,
                    set: capture.set,
                    ..fix::Args::default()
                };
                json!(fix::fix_one(&mut replay, &args)?)
            }
        }
        "check" => {
            let args: check::Args = parse(arguments)?;
            let selected = check::selected(project, &args.ids)?;
            json!(check::check_all(&replay, selected, args.seeded, |_| {}))
        }
        "keep" => {
            let capture: Capture = parse(arguments)?;
            let edits = Edits {
                routes: capture.routes,
                set: capture.set,
                ..Edits::default()
            };
            let pin = keep::stated(capture.expect, capture.expect_failure)?;
            let id = &capture.id;
            if edits.any() {
                json!(port::port_one(&replay, id, &edits, &flags, pin)?)
            } else {
                json!(keep::keep_one(&replay, id, keep::Shrink::Yes, pin)?)
            }
        }
        "remove" => json!(remove::remove_one(project, &parse(arguments)?)?),
        other => return Err(CliError::Usage(format!("unknown tool {other}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_schema_and_ids_are_described() {
        let tools = tools();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let expected = ["bugs", "get", "fix", "keep", "check", "remove"];
        assert_eq!(names, expected);
        for tool in tools.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            let id = &tool["inputSchema"]["properties"]["id"];
            assert!(id.is_null() || id["type"] == "string", "{tool}");
        }
    }
}
