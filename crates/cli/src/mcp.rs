//! `reproit mcp`: the commands as MCP tools over stdio, JSON-RPC 2.0, one message per line.
//! Only JSON-RPC goes to stdout. The app that replay starts writes to stderr.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use reproit_record::TraceId;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::commands::{self, Done, KeepMode, Scope};
use crate::create;
use crate::project::{Project, parse_id};
use crate::values::{self, Overrides};

const PROTOCOL_VERSION: &str = "2025-06-18";
/// The longest request line. A longer one is refused, not buffered.
const MAX_LINE_BYTES: u64 = 8 * 1024 * 1024;

/// Serves until stdin closes. Returns the exit code.
pub async fn serve() -> i32 {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    loop {
        let mut line = String::new();
        let read = (&mut stdin).take(MAX_LINE_BYTES + 1).read_line(&mut line).await;
        let (reply, last) = match read {
            Ok(0) => return 0,
            // The rest of a long line would parse as junk, so the session ends after the reply.
            Ok(n) if n as u64 > MAX_LINE_BYTES => {
                (Some(error(&Value::Null, -32600, "request line is too long")), true)
            }
            Ok(_) => (handle_line(&line).await, false),
            Err(err) => (Some(error(&Value::Null, -32700, &err.to_string())), true),
        };
        if let Some(reply) = reply {
            let text = format!("{reply}\n");
            if stdout.write_all(text.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                return 2;
            }
        }
        if last {
            return 2;
        }
    }
}

/// The reply to one line, or `None` for a notification or a blank line.
pub async fn handle_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Some(error(&Value::Null, -32700, "parse error"));
    };
    let id = message.get("id")?.clone();
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    let result = match method {
        "initialize" => Ok(initialize(params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => Ok(call_tool(params).await),
        _ => Err(format!("method not found: {method}")),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(message) => error(&id, -32601, &message),
    })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn initialize(params: &Value) -> Value {
    let version = params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "reproit", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn tools() -> Value {
    let id = json!({"type": "string", "description": "capture id, f-<13 digits>-<8 hex>"});
    let answers = json!({
        "type": "array",
        "description": "replies for calls the capture does not hold",
        "items": {"type": "object", "required": ["key", "file"], "properties": {
            "key": {"type": "string", "description": "call key, e.g. pg:select:3fa2c4e1b0d9"},
            "file": {"type": "string", "description": "path to the answer JSON file"},
        }},
    });
    let diff = json!({"type": "boolean", "description": "also diff a bug capture"});
    let values = json!({"type": "object", "description":
        "name: JSON value given to every record_value read of name (e.g. a flipped flag)"});
    json!([
        {"name": "list", "description":
            "List captures, newest first. kept: only kept checks. all: both (wins). success: only \
            success checks.",
         "inputSchema": {"type": "object", "properties": {"kept": {"type": "boolean"},
             "all": {"type": "boolean"}, "success": {"type": "boolean"}}}},
        {"name": "replay", "description":
            "Replay a capture offline. result is fixed, still_fails, or diverged (pass or \
            regression for a success check). behavior lists the response and write differences.",
         "inputSchema": {"type": "object", "required": ["id"], "properties": {"id": id,
             "answers": answers, "values": values, "diff": diff}}},
        {"name": "keep", "description":
            "Replay a capture and keep it as a check if fixed (or a passing success check). The \
            check stores the answers. update: add the answers to the existing kept check.",
         "inputSchema": {"type": "object", "required": ["id"], "properties": {"id": id,
             "answers": answers, "update": {"type": "boolean"},
             "name": {"type": "string", "description": "display name of the kept check"}}}},
        {"name": "check", "description": "Replay every kept check. A success check that answers \
            or writes differently has result regression and a behavior diff.",
         "inputSchema": {"type": "object", "properties": {"diff": diff, "values": values}}},
        {"name": "trace", "description":
            "Replay every capture of one trace across services offline. result as for replay.",
         "inputSchema": {"type": "object", "required": ["trace_id"], "properties": {
             "trace_id": {"type": "string"},
             "services": {"type": "array", "items": {"type": "string"},
                          "description": "name=path[:command] (default: .reproit/system.toml)"},
             "answers": answers, "values": values}}},
        {"name": "create", "description": "Author a capture from a spec and verify it offline. \
            result is created (with the f-... id), or diverged (call_key and a snippet to add \
            to calls). A spec that does not fail is refused. success: a happy-path check, \
            published only when replay answers 2xx with no failed assert.",
         "inputSchema": {"type": "object", "required": ["spec"], "properties": {
             "success": {"type": "boolean"}, "spec": {
             "type": "object", "required": ["request"], "description":
                 "request {method, path, headers, body}, calls {call_key: answer}, clock, env, \
                  auth_claims, service, expect_failure {status, error_kind}, name, success"}}}},
    ])
}

async fn call_tool(params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or_default();
    let args = &params["arguments"];
    let (text, is_error) = match run_tool(name, args).await {
        Ok(done) => (done.json.to_string(), done.code == 2),
        Err(err) => (json!({"result": "error", "message": format!("{err:#}")}).to_string(), true),
    };
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

async fn run_tool(name: &str, args: &Value) -> Result<Done> {
    let id = || args["id"].as_str().context("argument id is required").and_then(parse_id);
    match name {
        "list" => {
            let flag = |name: &str| args[name].as_bool().unwrap_or(false);
            let scope = Scope::from_flags(flag("kept"), flag("all"));
            commands::list(&Project::open()?, scope, flag("success")).await
        }
        "check" => {
            let opts = commands::CheckOpts {
                diff: args["diff"].as_bool().unwrap_or(false),
                ..Default::default()
            };
            commands::check(&Project::open()?, &[], &value_args(&args["values"])?, opts).await
        }
        "create" => {
            let success = args["success"].as_bool().unwrap_or(false);
            create::create(&Project::open()?, &args["spec"], None, success).await
        }
        "trace" => {
            let trace = args["trace_id"].as_str().context("argument trace_id is required")?;
            let trace = TraceId::try_from(trace.to_owned()).map_err(|e| anyhow!("{e}"))?;
            let services: Vec<String> = match &args["services"] {
                Value::Null => Vec::new(),
                list => serde_json::from_value(list.clone()).context("services: strings")?,
            };
            let values = value_args(&args["values"])?;
            commands::trace(&trace, &services, &answer_args(&args["answers"])?, &values).await
        }
        "keep" => {
            let (id, answers) = (id()?, answer_args(&args["answers"])?);
            let update = args["update"].as_bool().unwrap_or(false);
            let mode = if update { KeepMode::Update } else { KeepMode::New };
            let name = args["name"].as_str();
            commands::keep(&Project::open()?, &id, name, &answers, mode).await
        }
        "replay" => {
            let id = id()?;
            let answers = answer_args(&args["answers"])?;
            let (values, diff) = (value_args(&args["values"])?, args["diff"].as_bool());
            let diff = diff.unwrap_or(false);
            commands::replay_id(&Project::open()?, &id, &answers, &values, diff).await
        }
        _ => Err(anyhow!("unknown tool {name:?}")),
    }
}

fn value_args(value: &Value) -> Result<Overrides> {
    match value {
        Value::Null => Ok(Overrides::new()),
        Value::Object(map) => values::collect(map.clone()),
        _ => bail!("values must be an object of name: JSON value"),
    }
}

fn answer_args(value: &Value) -> Result<Vec<(String, PathBuf)>> {
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => bail!("answers must be an array"),
    };
    items
        .iter()
        .map(|item| {
            let key = item["key"].as_str().context("each answer needs a key")?;
            let file = item["file"].as_str().context("each answer needs a file")?;
            Ok((key.to_owned(), PathBuf::from(file)))
        })
        .collect()
}
