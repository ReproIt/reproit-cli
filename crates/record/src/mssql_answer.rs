//! The SQL Server `--answer` shape: a result set, a count of affected rows, or an error.
//! Parsing checks every cell against its column type, so that the TDS encoder cannot fail.

use serde_json::{Map, Value};

use crate::mssql_value::{
    MAX_PRECISION, decimal_scale, parse_date, parse_datetime2, parse_decimal, parse_guid,
};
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
    /// `uniqueidentifier`, a GUID.
    Uniqueidentifier,
    /// `decimal(precision, scale)`, also named `numeric`.
    Decimal {
        precision: u8,
        scale: u8,
    },
    /// `datetime2(7)`, with no time zone.
    Datetime2,
    /// `date`, which `SqlClient` needs for a `DateOnly`.
    Date,
}

/// One cell. The parser makes it fit the column type.
#[derive(Clone, Debug, PartialEq)]
pub enum MssqlCell {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    /// A GUID in text order, the way `3f2504e0-4f89-11d3-9a0c-0305e82c3301` reads.
    Guid([u8; 16]),
    /// A decimal as its sign and its digits without the point, at the scale of the column.
    Decimal {
        negative: bool,
        magnitude: u128,
    },
    /// A `datetime2(7)`: days since 0001-01-01 and 100 ns ticks since midnight.
    Datetime2 {
        days: u32,
        ticks: u64,
    },
    /// A `date`: days since 0001-01-01.
    Date {
        days: u32,
    },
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
        let kind = match named[i] {
            Some(Named::Fixed(kind)) => kind,
            Some(Named::Decimal) => infer_decimal(&column, name)?,
            None => infer(&column),
        };
        for (cells, value) in table.iter_mut().zip(column) {
            cells.push(cell(kind, value).ok_or_else(|| {
                RecordError::invalid("answer.rows", format!("{value} does not fit column {name:?}"))
            })?);
        }
        types.push(kind);
    }
    Ok(Answer::MssqlRows { columns, types, rows: table })
}

fn named_types(obj: &Map<String, Value>, count: usize) -> Result<Vec<Option<Named>>, RecordError> {
    let Some(types) = obj.get("types") else { return Ok(vec![None; count]) };
    let bad = |why: &str| RecordError::invalid("answer.types", why.to_owned());
    let types =
        types.as_array().filter(|t| t.len() == count).ok_or_else(|| bad("one per column"))?;
    types
        .iter()
        .map(|t| match t {
            Value::Null => Ok(None),
            Value::String(name) => parse_type(name).map(Some).ok_or_else(|| {
                bad("use tinyint, smallint, int, bigint, bit, float, nvarchar, uniqueidentifier, \
                    decimal, numeric, decimal(p,s), datetime2, date, or null")
            }),
            _ => Err(bad("expected a type name or null")),
        })
        .collect()
}

/// A column type from `types`. A decimal with no `(p,s)` takes its scale from the values.
#[derive(Clone, Copy)]
enum Named {
    Fixed(MssqlType),
    Decimal,
}

fn parse_type(name: &str) -> Option<Named> {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("decimal") || lower.starts_with("numeric") {
        return decimal_spec(&lower["decimal".len()..]);
    }
    Some(Named::Fixed(match lower.as_str() {
        "tinyint" => MssqlType::Tinyint,
        "smallint" => MssqlType::Smallint,
        "int" => MssqlType::Int,
        "bigint" => MssqlType::Bigint,
        "bit" => MssqlType::Bit,
        "float" => MssqlType::Float,
        "nvarchar" => MssqlType::Nvarchar,
        "uniqueidentifier" => MssqlType::Uniqueidentifier,
        "datetime2" => MssqlType::Datetime2,
        "date" => MssqlType::Date,
        _ => return None,
    }))
}

/// The part of a decimal type after its name: nothing, `(precision)`, or `(precision,scale)`.
fn decimal_spec(rest: &str) -> Option<Named> {
    if rest.is_empty() {
        return Some(Named::Decimal);
    }
    let args = rest.strip_prefix('(')?.strip_suffix(')')?;
    let mut parts = args.split(',').map(|p| p.trim().parse::<u8>().ok());
    let precision = parts.next().flatten();
    let scale = parts.next().unwrap_or(Some(0));
    let (precision, scale) = precision.zip(scale)?;
    let valid = (1..=MAX_PRECISION).contains(&precision) && scale <= precision;
    (valid && parts.next().is_none())
        .then_some(Named::Fixed(MssqlType::Decimal { precision, scale }))
}

/// `decimal(38, s)` where `s` is the most fraction digits that any value writes.
fn infer_decimal(column: &[&Value], name: &str) -> Result<MssqlType, RecordError> {
    let mut scale = 0;
    for value in column.iter().filter(|v| !v.is_null()) {
        let digits = decimal_text(value).and_then(|t| decimal_scale(&t)).ok_or_else(|| {
            let why = format!("{value} is not a decimal for column {name:?}");
            RecordError::invalid("answer.rows", why)
        })?;
        scale = scale.max(digits);
    }
    let scale = u8::try_from(scale).ok().filter(|s| *s <= MAX_PRECISION);
    let scale =
        scale.ok_or_else(|| RecordError::invalid("answer.rows", "decimal scale over 38"))?;
    Ok(MssqlType::Decimal { precision: MAX_PRECISION, scale })
}

/// The digits of a JSON number or string. A number goes through its own text, never `f64`
/// math, but `serde_json` has already read it as `f64`, so more than 15 digits need a string.
fn decimal_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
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
        MssqlType::Uniqueidentifier => MssqlCell::Guid(parse_guid(value.as_str()?)?),
        MssqlType::Decimal { precision, scale } => {
            let (negative, magnitude) = parse_decimal(&decimal_text(value)?, precision, scale)?;
            MssqlCell::Decimal { negative, magnitude }
        }
        MssqlType::Datetime2 => {
            let (days, ticks) = parse_datetime2(value.as_str()?)?;
            MssqlCell::Datetime2 { days, ticks }
        }
        MssqlType::Date => MssqlCell::Date { days: parse_date(value.as_str()?)? },
        MssqlType::Nvarchar => MssqlCell::Text(match value {
            Value::String(s) => s.clone(),
            Value::Bool(b) => if *b { "1" } else { "0" }.to_owned(),
            other => other.to_string(),
        }),
    })
}

// JSON has no NaN, so every parsed `Float` is equal to itself.
impl Eq for MssqlCell {}
