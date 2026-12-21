//! The SQL Server `--answer` shape: a result set, a count of affected rows, or an error.
//! Parsing checks every cell against its column type, so that the TDS encoder cannot fail.

use serde_json::{Map, Value};

use crate::{Answer, RecordError};

/// The column types an answer can name. Every column is nullable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MssqlType {
    Tinyint,
    Smallint,
    Int,
    Bigint,
    Bit,
    Float,
    Nvarchar,
}

/// One cell. The parser makes it fit the column type.
#[derive(Clone, Debug, PartialEq)]
pub enum MssqlCell {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
}

const KEYS: [&str; 4] = ["columns", "rows", "types", "affected_rows"];
/// `RAISERROR` with a message and no number uses 50000, the first user-defined error.
const USER_ERROR: u32 = 50_000;
const MAX_COLUMNS: usize = 1024;

pub(crate) fn parse_mssql(value: &Value) -> Result<Answer, RecordError> {
    let obj = value
        .as_object()
        .ok_or_else(|| RecordError::invalid("answer", "expected a JSON object"))?;
    if let Some(error) = obj.get("error") {
        return parse_error(error);
    }
    if let Some(key) = obj.keys().find(|k| !KEYS.contains(&k.as_str())) {
        let why = format!("{key:?} is not a key, use {}, or error", KEYS.join(", "));
        return Err(RecordError::invalid("answer", why));
    }
    if obj.contains_key("columns") {
        return parse_rows(obj);
    }
    if obj.contains_key("rows") || obj.contains_key("types") {
        return Err(RecordError::invalid("answer", "rows and types need \"columns\""));
    }
    let affected_rows = match obj.get("affected_rows") {
        None => 0,
        Some(n) => n
            .as_u64()
            .ok_or_else(|| RecordError::invalid("answer.affected_rows", "expected a count"))?,
    };
    Ok(Answer::MssqlOk { affected_rows })
}

fn parse_error(error: &Value) -> Result<Answer, RecordError> {
    if let Value::String(message) = error {
        return Ok(Answer::MssqlError { number: USER_ERROR, message: message.clone() });
    }
    let error = error.as_object().ok_or_else(|| {
        RecordError::invalid("answer.error", "expected a message or {\"number\", \"message\"}")
    })?;
    let message = error.get("message").and_then(Value::as_str);
    let message = message.ok_or_else(|| RecordError::invalid("answer.error", "message"))?;
    let number = match error.get("number") {
        None => USER_ERROR,
        Some(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| i32::try_from(*n).is_ok())
            .ok_or_else(|| RecordError::invalid("answer.error.number", "expected 0 to 2^31-1"))?,
    };
    Ok(Answer::MssqlError { number, message: message.to_owned() })
}

fn parse_rows(obj: &Map<String, Value>) -> Result<Answer, RecordError> {
    let columns: Vec<String> = obj
        .get("columns")
        .and_then(Value::as_array)
        .filter(|c| c.len() <= MAX_COLUMNS)
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected an array"))?
        .iter()
        .map(|c| c.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| RecordError::invalid("answer.columns", "expected strings"))?;
    let rows: Vec<&Vec<Value>> = obj
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            row.as_array().filter(|cells| cells.len() == columns.len()).ok_or_else(|| {
                RecordError::invalid("answer.rows", "each row needs one value per column")
            })
        })
        .collect::<Result<_, _>>()?;
    if columns.is_empty() {
        return Ok(Answer::MssqlOk { affected_rows: 0 });
    }
    let named = named_types(obj, columns.len())?;
    let mut types = Vec::new();
    let mut table: Vec<Vec<MssqlCell>> = vec![Vec::new(); rows.len()];
    for (i, name) in columns.iter().enumerate() {
        let column: Vec<&Value> = rows.iter().map(|row| &row[i]).collect();
        let kind = named[i].unwrap_or_else(|| infer(&column));
        for (cells, value) in table.iter_mut().zip(column) {
            cells.push(cell(kind, value).ok_or_else(|| {
                RecordError::invalid("answer.rows", format!("{value} does not fit column {name:?}"))
            })?);
        }
        types.push(kind);
    }
    Ok(Answer::MssqlRows { columns, types, rows: table })
}

fn named_types(
    obj: &Map<String, Value>,
    count: usize,
) -> Result<Vec<Option<MssqlType>>, RecordError> {
    let Some(types) = obj.get("types") else { return Ok(vec![None; count]) };
    let bad = |why: &str| RecordError::invalid("answer.types", why.to_owned());
    let types =
        types.as_array().filter(|t| t.len() == count).ok_or_else(|| bad("one per column"))?;
    types
        .iter()
        .map(|t| match t {
            Value::Null => Ok(None),
            Value::String(name) => parse_type(name).map(Some).ok_or_else(|| {
                bad("use tinyint, smallint, int, bigint, bit, float, nvarchar, or null")
            }),
            _ => Err(bad("expected a type name or null")),
        })
        .collect()
}

fn parse_type(name: &str) -> Option<MssqlType> {
    Some(match name.to_ascii_lowercase().as_str() {
        "tinyint" => MssqlType::Tinyint,
        "smallint" => MssqlType::Smallint,
        "int" => MssqlType::Int,
        "bigint" => MssqlType::Bigint,
        "bit" => MssqlType::Bit,
        "float" => MssqlType::Float,
        "nvarchar" => MssqlType::Nvarchar,
        _ => return None,
    })
}

/// The narrowest type that holds every value: integers are `int` or `bigint`, any other number
/// is `float`, booleans are `bit`, and everything else is text.
fn infer(column: &[&Value]) -> MssqlType {
    let mut seen = column.iter().filter(|v| !v.is_null()).peekable();
    if seen.peek().is_none() {
        return MssqlType::Nvarchar;
    }
    let all = |f: fn(&Value) -> bool| column.iter().filter(|v| !v.is_null()).all(|v| f(v));
    if all(Value::is_boolean) {
        MssqlType::Bit
    } else if all(|v| v.as_i64().is_some_and(|n| i32::try_from(n).is_ok())) {
        MssqlType::Int
    } else if all(|v| v.as_i64().is_some()) {
        MssqlType::Bigint
    } else if all(Value::is_number) {
        MssqlType::Float
    } else {
        MssqlType::Nvarchar
    }
}

fn cell(kind: MssqlType, value: &Value) -> Option<MssqlCell> {
    if value.is_null() {
        return Some(MssqlCell::Null);
    }
    let int = |min: i64, max: i64| value.as_i64().filter(|n| (min..=max).contains(n));
    Some(match kind {
        MssqlType::Tinyint => MssqlCell::Int(int(0, 255)?),
        MssqlType::Smallint => MssqlCell::Int(int(i64::from(i16::MIN), i64::from(i16::MAX))?),
        MssqlType::Int => MssqlCell::Int(int(i64::from(i32::MIN), i64::from(i32::MAX))?),
        MssqlType::Bigint => MssqlCell::Int(int(i64::MIN, i64::MAX)?),
        MssqlType::Bit => MssqlCell::Bool(match value {
            Value::Bool(b) => *b,
            other => int(0, 1)? == 1 && other.is_number(),
        }),
        MssqlType::Float => MssqlCell::Float(value.as_f64()?),
        MssqlType::Nvarchar => MssqlCell::Text(match value {
            Value::String(s) => s.clone(),
            Value::Bool(b) => if *b { "1" } else { "0" }.to_owned(),
            other => other.to_string(),
        }),
    })
}

// JSON has no NaN, so every parsed `Float` is equal to itself.
impl Eq for MssqlCell {}
