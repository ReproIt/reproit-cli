//! `reproit <id> --answer <call_key> <file.json>` gives replay a reply for a call that the
//! capture does not hold, or replaces a recorded reply. The file format follows the protocol of
//! the key:
//!
//! - `http`: `{"status": 200, "headers": {"content-type": "application/json"}, "body": ...}`.
//!   A string body is sent as it is. Any other JSON body is sent as JSON text.
//! - `pg`: `{"columns": ["id", "price"], "rows": [[1, null]], "command": "SELECT 1"}`, or
//!   `{"error": {"code": "23505", "message": "duplicate key"}}`. Values go in text format.
//! - `redis`: any JSON value. A string is a bulk string, an integer is an integer, `null` is a
//!   null reply, an array is an array, `{"status": "OK"}` is a simple string, and
//!   `{"error": "ERR ..."}` is an error.

use serde_json::Value;

use crate::{Body, Protocol, RecordError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Body,
    },
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        command: String,
    },
    PgError {
        code: String,
        message: String,
    },
    Redis(RedisValue),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedisValue {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Vec<u8>),
    Null,
    Array(Vec<RedisValue>),
}

impl Answer {
    /// # Errors
    /// The value does not have the shape of an answer for `protocol`.
    pub fn parse(protocol: Protocol, value: &Value) -> Result<Self, RecordError> {
        match protocol {
            Protocol::Http => parse_http(value),
            Protocol::Postgres => parse_pg(value),
            Protocol::Redis => parse_redis(value).map(Self::Redis),
        }
    }

    #[must_use]
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Http { .. } => Protocol::Http,
            Self::Rows { .. } | Self::PgError { .. } => Protocol::Postgres,
            Self::Redis(_) => Protocol::Redis,
        }
    }
}

fn object(value: &Value) -> Result<&serde_json::Map<String, Value>, RecordError> {
    value
        .as_object()
        .ok_or_else(|| RecordError::invalid("answer", "expected a JSON object"))
}

fn parse_http(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    let status = obj
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .filter(|s| (100..=599).contains(s))
        .ok_or_else(|| RecordError::invalid("answer.status", "expected 100 to 599"))?;
    let mut headers = Vec::new();
    if let Some(map) = obj.get("headers") {
        for (name, value) in object(map)? {
            let value = value
                .as_str()
                .ok_or_else(|| RecordError::invalid("answer.headers", name.clone()))?;
            headers.push((name.clone(), value.to_owned()));
        }
    }
    let body = match obj.get("body") {
        None | Some(Value::Null) => Body::default(),
        Some(Value::String(text)) => Body::Text(text.clone()),
        Some(other) => Body::Text(other.to_string()),
    };
    Ok(Answer::Http {
        status,
        headers,
        body,
    })
}

fn parse_pg(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    if let Some(error) = obj.get("error") {
        let error = object(error)?;
        let text = |field: &'static str| {
            error
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| RecordError::invalid("answer.error", field))
        };
        return Ok(Answer::PgError {
            code: text("code")?,
            message: text("message")?,
        });
    }
    let columns: Vec<String> = obj
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected an array"))?
        .iter()
        .map(|c| c.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected strings"))?;
    let mut rows = Vec::new();
    for row in obj
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let cells = row
            .as_array()
            .filter(|cells| cells.len() == columns.len())
            .ok_or_else(|| {
                RecordError::invalid("answer.rows", "each row needs one value per column")
            })?;
        rows.push(cells.iter().map(pg_text).collect());
    }
    let command = match obj.get("command").and_then(Value::as_str) {
        Some(command) => command.to_owned(),
        None => format!("SELECT {}", rows.len()),
    };
    Ok(Answer::Rows {
        columns,
        rows,
        command,
    })
}

fn pg_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "t" } else { "f" }.to_owned()),
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn parse_redis(value: &Value) -> Result<RedisValue, RecordError> {
    Ok(match value {
        Value::Null => RedisValue::Null,
        Value::Bool(b) => RedisValue::Int(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(int) => RedisValue::Int(int),
            None => RedisValue::Bulk(n.to_string().into_bytes()),
        },
        Value::String(s) => RedisValue::Bulk(s.clone().into_bytes()),
        Value::Array(items) => {
            RedisValue::Array(items.iter().map(parse_redis).collect::<Result<_, _>>()?)
        }
        Value::Object(obj) => match (obj.get("status"), obj.get("error")) {
            (Some(Value::String(s)), None) => RedisValue::Simple(s.clone()),
            (None, Some(Value::String(e))) => RedisValue::Error(e.clone()),
            _ => {
                return Err(RecordError::invalid(
                    "answer",
                    "expected {\"status\"} or {\"error\"}",
                ));
            }
        },
    })
}
