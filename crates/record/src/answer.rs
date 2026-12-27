//! `reproit <id> --answer <call_key> <file.json>` gives replay a reply for a call that the
//! capture does not hold, or replaces a recorded reply. The file format follows the protocol of
//! the key:
//!
//! - `http`: `{"status": 200, "headers": {"content-type": "application/json"}, "body": ...}`.
//!   A string body is sent as it is. Any other JSON body is sent as JSON text. An optional
//!   `"trailers": {"grpc-status": "0"}` (at most 64 string values) is sent as HTTP/2 trailers.
//! - Every protocol: a fault, `{"error": "timeout"}` or `{"error": "connection_refused"}`. Replay
//!   sends no reply and closes the connection, so the app's retry or fallback path runs at once.
//!   `timeout` takes an optional `"after_ms"` (an integer, 0 to 60000, default 0) that it waits
//!   before it closes. `connection_refused` closes at once. Both words are reserved: only
//!   `after_ms` can follow `timeout`, and Redis never reads them as an error message.
//! - `pg`: `{"columns": ["id", "price"], "rows": [[1, null]], "command": "SELECT 1"}`, with an
//!   optional `"types": ["int4", null]` (see [`PgType`]), or
//!   `{"error": {"code": "23505", "message": "duplicate key"}}`, or `{"error": "message"}` for
//!   SQLSTATE `XX000`.
//! - `redis`: any JSON value. A string is a bulk string, an integer is an integer, `null` is a
//!   null reply, an array is an array, `{"status": "OK"}` is a simple string, and
//!   `{"error": "ERR ..."}` is an error.
//! - `mysql`: `{"columns": ["id"], "rows": [[1]]}` (values go as text), `{"affected_rows": 1,
//!   "last_insert_id": 7}`, `{"error": {"code": 1062, "message": "duplicate entry"}}`,
//!   `{"error": "message"}` for code 1105, or for a
//!   `mysql:prepare:` key `{"params": 2}`.
//! - `mssql`: `{"columns": ["id", "name"], "rows": [[1, "a"]]}` with an optional `"types": ["int",
//!   null]` (tinyint, smallint, int, bigint, bit, float, nvarchar, or null to infer from the
//!   values), `{"affected_rows": 1}`, `{"error": {"number": 2627, "message": "duplicate key"}}`,
//!   or `{"error": "message"}` for number 50000.
//! - `mongo`: the reply document in extended JSON, for example `{"cursor": {"id":
//!   {"$numberLong": "0"}, "ns": "shop.orders", "firstBatch": [{"_id": 7}]}}`. A cursor ID is
//!   an int64, so it needs `$numberLong`. `"ok": 1` is added when it is missing.
//!   `{"error": "message"}` is `{"ok": 0, "errmsg": "message", "code": 1}`.
//! - `nats`, `amqp`, `kafka`: `{"ack": true}` accepts the publish and `{"ack": false}` refuses
//!   it: a NATS `-ERR` or a reply with status 503, an AMQP `Basic.Nack`, or a Kafka error code.

use serde_json::Value;

use crate::pg_answer::{PgType, pg_table};
use crate::{Body, Call, MssqlCell, MssqlType, Protocol, RecordError};

/// The keys of a Postgres answer object.
const PG_KEYS: [&str; 5] = ["columns", "rows", "command", "types", "error"];
const REDIS_OBJECT: &str = "a Redis answer object has exactly one key, \"status\" (a simple \
    string such as {\"status\": \"OK\"}) or \"error\" (such as {\"error\": \"ERR wrong type\"}) \
    with a string value. Other replies are plain JSON: an integer such as 1 for INCR, DEL, or \
    EXPIRE, a string for a bulk string, null, or an array";

/// The longest `after_ms` of a timeout fault.
const MAX_FAULT_MS: u64 = 60_000;
/// MongoDB `InternalError`, the code of an error-message answer.
const MONGO_ERROR_CODE: i32 = 1;

/// A failure of the call itself. Replay sends no reply and closes the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The server goes silent for `after_ms`, then the connection closes.
    Timeout {
        after_ms: u64,
    },
    ConnectionRefused,
}

impl Fault {
    /// How long replay waits before it closes the connection.
    #[must_use]
    pub fn after_ms(self) -> u64 {
        match self {
            Self::Timeout { after_ms } => after_ms,
            Self::ConnectionRefused => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Fault {
        protocol: Protocol,
        fault: Fault,
    },
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Body,
        /// HTTP/2 trailers, names in lowercase. HTTP/1.1 replay drops them.
        trailers: Vec<(String, String)>,
    },
    Rows {
        columns: Vec<String>,
        /// One type per column. Cells hold the text form of their type.
        types: Vec<PgType>,
        rows: Vec<Vec<Option<String>>>,
        command: String,
    },
    PgError {
        code: String,
        message: String,
    },
    Redis(RedisValue),
    MysqlRows {
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
    },
    MysqlOk {
        affected_rows: u64,
        last_insert_id: u64,
    },
    MysqlError {
        code: u16,
        message: String,
    },
    /// The reply to a prepare: a statement with `params` parameters.
    MysqlPrepared {
        params: u16,
    },
    Mongo(serde_json::Map<String, Value>),
    MssqlRows {
        columns: Vec<String>,
        types: Vec<MssqlType>,
        rows: Vec<Vec<MssqlCell>>,
    },
    MssqlOk {
        affected_rows: u64,
    },
    MssqlError {
        number: u32,
        message: String,
    },
    /// A broker accepts (`ack`) or refuses a publish.
    Publish {
        ack: bool,
    },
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

/// The smallest valid reply for a call of `protocol`, as inline JSON that a developer edits. A
/// write (`Call::is_write`) gets a write reply: an affected-row count, a Redis `OK`, or a
/// MongoDB `n`. One exhaustive `match`, so a new protocol cannot ship without a template.
#[must_use]
pub fn answer_template(protocol: Protocol, write: bool) -> &'static str {
    match (protocol, write) {
        (Protocol::Http, _) => {
            r#"{"status":200,"headers":{"content-type":"application/json"},"body":{}}"#
        }
        (Protocol::Postgres | Protocol::Mysql | Protocol::Mssql, false) => {
            r#"{"columns":["id"],"rows":[[1]]}"#
        }
        (Protocol::Postgres, true) => r#"{"columns":[],"rows":[],"command":"INSERT 0 1"}"#,
        (Protocol::Mysql | Protocol::Mssql, true) => r#"{"affected_rows":1}"#,
        (Protocol::Redis, false) => r#""value""#,
        (Protocol::Redis, true) => r#"{"status":"OK"}"#,
        (Protocol::Mongo, false) => {
            r#"{"cursor":{"id":{"$numberLong":"0"},"ns":"db.collection","firstBatch":[]}}"#
        }
        (Protocol::Mongo, true) => r#"{"n":1}"#,
        (Protocol::Nats | Protocol::Amqp | Protocol::Kafka, _) => r#"{"ack":true}"#,
    }
}

/// The template for `call`. A Postgres write that returns rows needs rows in its reply, because the
/// app reads the first one.
#[must_use]
pub fn call_template(call: &Call) -> &'static str {
    let rows = match call {
        Call::Postgres { steps } => {
            steps.iter().filter(|step| step.execute).find_map(|step| rows_template(&step.sql))
        }
        _ => None,
    };
    rows.unwrap_or_else(|| answer_template(call.protocol(), call.is_write()))
}

/// The template for a Postgres statement that returns rows: a write with a `RETURNING` clause, or
/// a `SELECT`, also one that reads such a write in its `WITH` list. Only words outside literals,
/// quoted names, comments, and parentheses count, so the first verb found is the main one.
fn rows_template(sql: &str) -> Option<&'static str> {
    let (mut verb, mut depth, mut rest) = (None, 0usize, sql);
    while let Some(first) = rest.chars().next() {
        let skip = |from: usize, end: &str| {
            rest[from..].find(end).map_or(rest.len(), |at| from + at + end.len())
        };
        let word = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
        let used = match first {
            '\'' => skip(1, "'"),
            '"' => skip(1, "\""),
            '-' if rest.starts_with("--") => skip(2, "\n"),
            '/' if rest.starts_with("/*") => skip(2, "*/"),
            _ => word.max(first.len_utf8()),
        };
        let found = match rest[..used].to_ascii_lowercase().as_str() {
            "(" => {
                depth += 1;
                None
            }
            ")" => {
                depth = depth.saturating_sub(1);
                None
            }
            _ if depth > 0 => None,
            "returning" => return verb,
            "select" if verb.is_none() => return Some(answer_template(Protocol::Postgres, false)),
            "insert" => Some(r#"{"columns":["id"],"rows":[[1]],"command":"INSERT 0 1"}"#),
            "update" => Some(r#"{"columns":["id"],"rows":[[1]],"command":"UPDATE 1"}"#),
            "delete" => Some(r#"{"columns":["id"],"rows":[[1]],"command":"DELETE 1"}"#),
            "merge" => Some(r#"{"columns":["id"],"rows":[[1]],"command":"MERGE 1"}"#),
            _ => None,
        };
        verb = verb.or(found);
        rest = &rest[used..];
    }
    None
}

impl Answer {
    /// # Errors
    /// The value does not have the shape of an answer for `protocol`.
    pub fn parse(protocol: Protocol, value: &Value) -> Result<Self, RecordError> {
        if let Some(fault) = parse_fault(value)? {
            return Ok(Self::Fault { protocol, fault });
        }
        match protocol {
            Protocol::Http => parse_http(value),
            Protocol::Postgres => parse_pg(value),
            Protocol::Redis => parse_redis(value).map(Self::Redis),
            Protocol::Mysql => parse_mysql(value),
            Protocol::Mssql => crate::mssql_answer::parse_mssql(value),
            Protocol::Mongo => {
                let mut doc = object(value)?.clone();
                if let (1, Some(Value::String(message))) = (doc.len(), doc.get("error")) {
                    let fail =
                        serde_json::json!({"ok": 0, "errmsg": message, "code": MONGO_ERROR_CODE});
                    return Ok(Self::Mongo(object(&fail)?.clone()));
                }
                doc.entry("ok").or_insert(1.into());
                Ok(Self::Mongo(doc))
            }
            Protocol::Nats | Protocol::Amqp | Protocol::Kafka => parse_publish(value),
        }
    }
}

fn parse_publish(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    match (obj.len(), obj.get("ack")) {
        (1, Some(Value::Bool(ack))) => Ok(Answer::Publish { ack: *ack }),
        _ => Err(RecordError::invalid("answer", "a publish answer is {\"ack\": true} or false")),
    }
}

fn object(value: &Value) -> Result<&serde_json::Map<String, Value>, RecordError> {
    value.as_object().ok_or_else(|| RecordError::invalid("answer", "expected a JSON object"))
}

fn parse_fault(value: &Value) -> Result<Option<Fault>, RecordError> {
    let Some(obj) = value.as_object() else { return Ok(None) };
    let timeout = match obj.get("error").and_then(Value::as_str) {
        Some("timeout") => true,
        Some("connection_refused") => false,
        _ => return Ok(None),
    };
    let allowed: &[&str] = if timeout { &["error", "after_ms"] } else { &["error"] };
    if let Some(key) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(RecordError::invalid("answer", format!("{key:?} is not allowed in a fault")));
    }
    if !timeout {
        return Ok(Some(Fault::ConnectionRefused));
    }
    let after_ms =
        obj.get("after_ms").map_or(Some(0), |v| v.as_u64().filter(|n| *n <= MAX_FAULT_MS));
    let after_ms = after_ms.ok_or_else(|| {
        RecordError::invalid("answer.after_ms", format!("expected an integer 0 to {MAX_FAULT_MS}"))
    })?;
    Ok(Some(Fault::Timeout { after_ms }))
}

fn parse_http(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    if obj.contains_key("error") {
        let why = "HTTP has only the faults \"timeout\" and \"connection_refused\"";
        return Err(RecordError::invalid("answer.error", why));
    }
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
    let trailers = parse_trailers(obj.get("trailers"))?;
    Ok(Answer::Http { status, headers, body, trailers })
}

/// The most trailers one answer may carry.
const MAX_TRAILERS: usize = 64;
/// Names that cannot be trailers: connection-specific fields (RFC 9113, 8.2.2) and fields that
/// frame or route the message (RFC 9110, 6.5.1).
const FORBIDDEN_TRAILERS: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "host",
    "te",
    "trailer",
];

fn parse_trailers(value: Option<&Value>) -> Result<Vec<(String, String)>, RecordError> {
    let Some(value) = value else { return Ok(Vec::new()) };
    let map = value.as_object().ok_or_else(|| {
        RecordError::invalid("answer.trailers", "expected an object of string values")
    })?;
    if map.len() > MAX_TRAILERS {
        let why = format!("{} trailers, at most {MAX_TRAILERS}", map.len());
        return Err(RecordError::invalid("answer.trailers", why));
    }
    let mut trailers: Vec<(String, String)> = Vec::with_capacity(map.len());
    for (name, value) in map {
        let lower = name.to_ascii_lowercase();
        let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
        if lower.is_empty() || !lower.chars().all(token) {
            let why = format!("{name:?} is not a valid header name (pseudo-headers are refused)");
            return Err(RecordError::invalid("answer.trailers", why));
        }
        if FORBIDDEN_TRAILERS.contains(&lower.as_str()) {
            let why = format!("{name:?} cannot be a trailer");
            return Err(RecordError::invalid("answer.trailers", why));
        }
        let visible = |t: &&str| t.bytes().all(|b| b == b'\t' || (b' '..0x7f).contains(&b));
        let text = value.as_str().filter(visible).ok_or_else(|| {
            let why = format!("the value of {name:?} must be a string of visible ASCII");
            RecordError::invalid("answer.trailers", why)
        })?;
        if trailers.iter().any(|(seen, _)| *seen == lower) {
            let why = format!("{name:?} appears twice");
            return Err(RecordError::invalid("answer.trailers", why));
        }
        trailers.push((lower, text.to_owned()));
    }
    Ok(trailers)
}

fn parse_pg(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    if let Some(key) = obj.keys().find(|k| !PG_KEYS.contains(&k.as_str())) {
        let why = format!("{key:?} is not a key, use {}", PG_KEYS.join(", "));
        return Err(RecordError::invalid("answer", why));
    }
    if let Some(Value::String(message)) = obj.get("error") {
        return Ok(Answer::PgError { code: "XX000".to_owned(), message: message.clone() });
    }
    if let Some(error) = obj.get("error") {
        let error = object(error)?;
        let text = |field: &'static str| {
            error
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| RecordError::invalid("answer.error", field))
        };
        return Ok(Answer::PgError { code: text("code")?, message: text("message")? });
    }
    let (columns, rows) = table(obj)?;
    let (columns, types, rows) = pg_table(obj, columns, &rows)?;
    let command = match obj.get("command").and_then(Value::as_str) {
        Some(command) => command.to_owned(),
        None => format!("SELECT {}", rows.len()),
    };
    Ok(Answer::Rows { columns, types, rows, command })
}

type Table<'a> = (Vec<String>, Vec<&'a Vec<Value>>);

fn table(obj: &serde_json::Map<String, Value>) -> Result<Table<'_>, RecordError> {
    let columns: Vec<String> = obj
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected an array"))?
        .iter()
        .map(|c| c.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected strings"))?;
    let mut rows = Vec::new();
    for row in obj.get("rows").and_then(Value::as_array).into_iter().flatten() {
        let cells =
            row.as_array().filter(|cells| cells.len() == columns.len()).ok_or_else(|| {
                RecordError::invalid("answer.rows", "each row needs one value per column")
            })?;
        rows.push(cells);
    }
    Ok((columns, rows))
}

fn parse_mysql(value: &Value) -> Result<Answer, RecordError> {
    let obj = object(value)?;
    let number = |obj: &serde_json::Map<String, Value>, field: &'static str| {
        obj.get(field).map_or(Ok(0), |v| {
            v.as_u64().ok_or_else(|| RecordError::invalid("answer", format!("{field} not a count")))
        })
    };
    let small = |n: u64, field: &'static str| {
        u16::try_from(n).map_err(|_| RecordError::invalid("answer", format!("{field} too large")))
    };
    if let Some(Value::String(message)) = obj.get("error") {
        return Ok(Answer::MysqlError { code: 1105, message: message.clone() });
    }
    if let Some(error) = obj.get("error") {
        let error = object(error)?;
        let message = error.get("message").and_then(Value::as_str);
        let message = message.ok_or_else(|| RecordError::invalid("answer.error", "message"))?;
        let code = small(number(error, "code")?, "code")?;
        return Ok(Answer::MysqlError { code, message: message.to_owned() });
    }
    if obj.contains_key("params") {
        return Ok(Answer::MysqlPrepared { params: small(number(obj, "params")?, "params")? });
    }
    if obj.contains_key("columns") {
        let (columns, rows) = table(obj)?;
        let rows = rows.iter().map(|row| row.iter().map(mysql_text).collect()).collect();
        return Ok(Answer::MysqlRows { columns, rows });
    }
    let (affected_rows, last_insert_id) =
        (number(obj, "affected_rows")?, number(obj, "last_insert_id")?);
    Ok(Answer::MysqlOk { affected_rows, last_insert_id })
}

fn mysql_text(value: &Value) -> Option<String> {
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
        Value::Object(obj) => match (obj.len(), obj.get("status"), obj.get("error")) {
            (1, Some(Value::String(s)), None) => RedisValue::Simple(s.clone()),
            (1, None, Some(Value::String(e))) => RedisValue::Error(e.clone()),
            _ => return Err(RecordError::invalid("answer", REDIS_OBJECT)),
        },
    })
}
