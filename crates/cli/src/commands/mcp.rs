//! `reproit mcp`: the same operations as the CLI for agents, as a Model
//! Context Protocol server on stdio (JSON-RPC 2.0, one message per line).
//! Tools: list, get, triage, replay (with effect overrides), check, port,
//! keep, and remove. Every tool returns the JSON the CLI prints with
//! `--json`.

use std::io::{BufRead, Read, Write};
use std::process::ExitCode;

use reproit_engine::compare::compare;
use serde_json::{Value, json};

use crate::app::{self, ReplayOptions};
use crate::commands::{check, debug, keep, list, port, remove, triage};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// One request line. A larger line is rejected.
const LINE_BYTES: usize = 1024 * 1024;

pub fn run() -> Result<ExitCode, CliError> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        let read = stdin
            .lock()
            .take(LINE_BYTES as u64 + 1)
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
            writeln!(stdout, "{reply}").map_err(|e| CliError::io("stdout", &e))?;
            stdout.flush().map_err(|e| CliError::io("stdout", &e))?;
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
            let arguments = &request["params"]["arguments"];
            match call(name, arguments) {
                Ok(value) => tool_result(&value, false),
                Err(error) => tool_result(&json!({ "error": error.to_string() }), true),
            }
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

fn tool_result(value: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tools() -> Value {
    let id = json!({ "type": "string", "description": "Capture or kept check ID" });
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
        })
    };
    json!([
        tool(
            "list",
            "List captures in the sink, newest first.",
            json!({ "label": { "type": "string", "enum": ["failure", "success"] } }),
            &[]
        ),
        tool(
            "get",
            "Read one capture or kept check.",
            json!({ "id": id }),
            &["id"]
        ),
        tool(
            "triage",
            "List failure groups, or set priority, assignee, or state of one group.",
            json!({ "identity": { "type": "string" }, "priority": { "type": "string" },
                    "assign": { "type": "string" }, "state": { "type": "string", "enum": ["open", "fixed", "ignored"] } }),
            &[]
        ),
        tool(
            "replay",
            "Replay one capture, with optional effect overrides like effect.3.result=<json>.",
            json!({ "id": id, "set": { "type": "array", "items": { "type": "string" } } }),
            &["id"]
        ),
        tool(
            "check",
            "Replay kept checks (or the given IDs) and compare outcomes.",
            json!({ "ids": { "type": "array", "items": { "type": "string" } } }),
            &[]
        ),
        tool(
            "port",
            "Translate a check to a reworked API and keep it if replay accepts it.",
            json!({ "id": id, "routes": { "type": "array", "items": { "type": "string" } },
                    "set": { "type": "array", "items": { "type": "string" } } }),
            &["id"]
        ),
        tool(
            "keep",
            "Keep a capture as a check in reproit/kept/.",
            json!({ "id": id }),
            &["id"]
        ),
        tool(
            "remove",
            "Remove a kept check (needs a reason) or a raw capture.",
            json!({ "id": id, "reason": { "type": "string" } }),
            &["id"]
        ),
    ])
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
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
    let value = match name {
        "list" => {
            let label = text(&arguments["label"]);
            let rows: Vec<list::Row> = sink::stored(&project)?
                .iter()
                .filter(|c| {
                    label
                        .as_deref()
                        .is_none_or(|l| format!("{:?}", c.label).eq_ignore_ascii_case(l))
                })
                .map(list::Row::of)
                .collect();
            json!(rows)
        }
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
            app::build(&project)?;
            let ids = strings(&arguments["ids"]);
            let selected: Vec<(reproit_record::Capture, sink::Source)> = if ids.is_empty() {
                sink::kept(&project)?
                    .into_iter()
                    .map(|(path, c)| (c, sink::Source::Kept(path)))
                    .collect()
            } else {
                ids.iter()
                    .map(|id| sink::load(&project, id))
                    .collect::<Result<_, _>>()?
            };
            let results = selected
                .iter()
                .map(|(capture, source)| check::check_one(&project, capture, source, &options))
                .collect::<Result<Vec<_>, _>>()?;
            json!(results)
        }
        "port" => {
            app::build(&project)?;
            let args = port::Args {
                id: id()?,
                routes: strings(&arguments["routes"]),
                set: strings(&arguments["set"]),
                ..port::Args::default()
            };
            json!(port::port_one(&project, &args)?)
        }
        "keep" => {
            app::build(&project)?;
            let (capture, source) = sink::load(&project, &id()?)?;
            json!(keep::keep_one(&project, capture, &source, &options, true)?)
        }
        "remove" => json!(remove::remove_one(
            &project,
            &id()?,
            text(&arguments["reason"]).as_deref()
        )?),
        other => return Err(CliError::Usage(format!("unknown tool {other}"))),
    };
    Ok(value)
}
