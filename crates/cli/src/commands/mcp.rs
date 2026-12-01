//! `reproit mcp`: the same operations as the CLI for agents, as a Model
//! Context Protocol server on stdio (JSON-RPC 2.0, one message per line).
//! Tools: list, get, triage, diff, replay (with effect overrides), check,
//! want, port, keep, and remove. Every tool returns the JSON the CLI prints
//! with `--json`.

use std::io::{BufRead, Read, Write};
use std::process::ExitCode;

use reproit_engine::compare::compare;
use reproit_record::limits::WANT_WAIT;
use serde_json::{Value, json};

use crate::app::{self, ReplayOptions};
use crate::commands::{check, debug, diff, keep, list, port, remove, triage, want};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// One request line. A larger line is rejected.
const LINE_BYTES: usize = 1024 * 1024;

/// The tools and their input schemas, as `tools/list` returns them.
const TOOLS: &str = r#"[
  {"name": "list", "description": "List captures in the sink, newest first.",
   "inputSchema": {"type": "object", "required": [], "properties": {
     "label": {"type": "string", "enum": ["failure", "success"]}}}},
  {"name": "get", "description": "Read one capture or kept check.",
   "inputSchema": {"type": "object", "required": ["id"], "properties": {"id": "ID"}}},
  {"name": "triage",
   "description": "List failure groups, or set priority, assignee, or state of one group.",
   "inputSchema": {"type": "object", "required": [], "properties": {
     "identity": {"type": "string"}, "priority": {"type": "string"},
     "assign": {"type": "string"},
     "state": {"type": "string", "enum": ["open", "fixed", "ignored"]}}}},
  {"name": "diff",
   "description":
     "Show what separates failures from successes: a failure ID or an error identity.",
   "inputSchema": {"type": "object", "required": ["target"], "properties": {
     "target": {"type": "string"}}}},
  {"name": "replay",
   "description":
     "Replay one capture, with optional effect overrides like effect.3.result=<json>.",
   "inputSchema": {"type": "object", "required": ["id"], "properties": {
     "id": "ID", "set": {"type": "array", "items": {"type": "string"}}}}},
  {"name": "check", "description": "Replay kept checks (or the given IDs) and compare outcomes.",
   "inputSchema": {"type": "object", "required": [], "properties": {
     "ids": {"type": "array", "items": {"type": "string"}}}}},
  {"name": "want",
   "description":
     "Ask the running instances for a past request by its request ID, and wait for it.",
   "inputSchema": {"type": "object", "required": ["request_id"], "properties": {
     "request_id": {"type": "string"},
     "wait": {"type": "integer", "minimum": 10, "maximum": 120}}}},
  {"name": "port",
   "description": "Translate a check to a reworked API and keep it if replay accepts it.",
   "inputSchema": {"type": "object", "required": ["id"], "properties": {
     "id": "ID", "routes": {"type": "array", "items": {"type": "string"}},
     "set": {"type": "array", "items": {"type": "string"}}}}},
  {"name": "keep", "description": "Keep a capture as a check in reproit/kept/.",
   "inputSchema": {"type": "object", "required": ["id"], "properties": {"id": "ID"}}},
  {"name": "remove", "description": "Remove a kept check (needs a reason) or a raw capture.",
   "inputSchema": {"type": "object", "required": ["id"], "properties": {
     "id": "ID", "reason": {"type": "string"}}}}
]"#;

pub fn run() -> Result<ExitCode, CliError> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        let mut limited = stdin.lock().take(LINE_BYTES as u64 + 1);
        let read = limited
            .read_line(&mut line)
            .map_err(|e| CliError::io("stdin", &e))?;
        if read == 0 {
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
            writeln!(stdout, "{reply}")
                .and_then(|()| stdout.flush())
                .map_err(|e| CliError::io("stdout", &e))?;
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
            let (value, is_error) = match call(name, &request["params"]["arguments"]) {
                Ok(value) => (value, false),
                Err(error) => (json!({ "error": error.to_string() }), true),
            };
            let text = serde_json::to_string_pretty(&value).unwrap_or_default();
            json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
        }
        _ => {
            return Some(error_reply(
                &id,
                -32601,
                &format!("unknown method {method}"),
            ));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// `TOOLS`, with each `"ID"` placeholder replaced by the schema of an ID.
fn tools() -> Value {
    let mut tools: Value = serde_json::from_str(TOOLS).expect("TOOLS is valid JSON");
    let id = json!({ "type": "string", "description": "Capture or kept check ID" });
    for tool in tools.as_array_mut().into_iter().flatten() {
        if let Some(slot) = tool.pointer_mut("/inputSchema/properties/id") {
            *slot = id.clone();
        }
    }
    tools
}

fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().into_iter().flatten();
    items
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn call(name: &str, arguments: &Value) -> Result<Value, CliError> {
    let project = Project::find()?;
    let id =
        || text(&arguments["id"]).ok_or_else(|| CliError::Usage("argument id is required".into()));
    let options = ReplayOptions {
        sandbox: true,
        ..ReplayOptions::default()
    };
    // Each tool that replays builds the app first, like the CLI without --no-build.
    if matches!(name, "check" | "port" | "keep") {
        app::build(&project)?;
    }
    let value = match name {
        "list" => json!(list::rows(&project, arguments["label"].as_str())?),
        "get" => json!(sink::load(&project, &id()?)?.0),
        "triage" => match text(&arguments["identity"]) {
            None => json!(triage::groups(&project)?),
            Some(identity) => {
                let args = triage::Args {
                    identity: None,
                    priority: text(&arguments["priority"]),
                    assign: text(&arguments["assign"]),
                    state: text(&arguments["state"]),
                };
                json!(triage::update(&project, &identity, &args)?)
            }
        },
        "diff" => {
            let target = text(&arguments["target"]);
            let target =
                target.ok_or_else(|| CliError::Usage("argument target is required".into()));
            json!(diff::diff(&project, &target?)?)
        }
        "replay" => {
            let (capture, _) = sink::load(&project, &id()?)?;
            let overrides = strings(&arguments["set"])
                .iter()
                .map(|setting| debug::parse_override(setting, &capture.target.id))
                .collect::<Result<Vec<_>, _>>()?;
            app::build(&project)?;
            let options = ReplayOptions {
                overrides,
                ..options
            };
            let end = app::replay(&project, &capture, &options)?;
            json!(compare(&capture, &end, &project.config.compare.ignore))
        }
        "check" => {
            let selected = check::selected(&project, &strings(&arguments["ids"]))?;
            let results = selected
                .iter()
                .map(|(capture, source)| {
                    check::check_one(&project, capture, source, &options, false)
                })
                .collect::<Result<Vec<_>, _>>()?;
            json!(results)
        }
        "want" => {
            let request_id = text(&arguments["request_id"]).unwrap_or_default();
            let wait = arguments["wait"].as_u64().unwrap_or(WANT_WAIT.as_secs());
            json!(want::want(&project, &request_id, wait)?)
        }
        "port" => {
            let routes = strings(&arguments["routes"]);
            let set = strings(&arguments["set"]);
            let args = port::Args {
                id: id()?,
                routes,
                set,
                ..port::Args::default()
            };
            json!(port::port_one(&project, &args, &options)?)
        }
        "keep" => {
            let (capture, source) = sink::load(&project, &id()?)?;
            json!(keep::keep_one(&project, capture, &source, &options, true)?)
        }
        "remove" => {
            let reason = text(&arguments["reason"]);
            json!(remove::remove_one(&project, &id()?, reason.as_deref())?)
        }
        other => return Err(CliError::Usage(format!("unknown tool {other}"))),
    };
    Ok(value)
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
        let expected = [
            "list", "get", "triage", "diff", "replay", "check", "want", "port", "keep", "remove",
        ];
        assert_eq!(names, expected);
        for tool in tools.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            let id = &tool["inputSchema"]["properties"]["id"];
            assert!(id.is_null() || id["type"] == "string", "{tool}");
        }
    }
}
