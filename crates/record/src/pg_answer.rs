//! The column types of a Postgres `--answer`. Replay sends each column with a real type OID, so
//! drivers parse numbers as numbers and booleans as booleans. A type comes from the optional
//! `"types"` list, else from the JSON values of the column, else it is `text`.

use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::RecordError;

/// The type of an answer column. `int8` is only for integers that do not fit `int4`: a real
/// `bigint` column, which node-postgres also gives as a string, so small integers stay `int4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgType {
    Int4,
    Int8,
    Float8,
    Bool,
    Text,
    Jsonb,
    /// Only from `"types"`: a decimal string or a JSON number.
    Numeric,
    /// Only from `"types"`: an RFC 3339 string. Cells hold the UTC text form that Postgres sends.
    Timestamptz,
    /// Only from `"types"`: the same string with no offset, as a column without time zone has it.
    Timestamp,
}

impl PgType {
    const ALL: [Self; 9] = [
        Self::Int4,
        Self::Int8,
        Self::Float8,
        Self::Bool,
        Self::Text,
        Self::Jsonb,
        Self::Numeric,
        Self::Timestamptz,
        Self::Timestamp,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Int4 => "int4",
            Self::Int8 => "int8",
            Self::Float8 => "float8",
            Self::Bool => "bool",
            Self::Text => "text",
            Self::Jsonb => "jsonb",
            Self::Numeric => "numeric",
            Self::Timestamptz => "timestamptz",
            Self::Timestamp => "timestamp",
        }
    }

    /// The type that a JSON value suggests. `null` suggests none.
    fn of(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Null => return None,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.is_f64() => Self::Float8,
            Value::Number(n) => match n.as_i64().map(i32::try_from) {
                Some(Ok(_)) => Self::Int4,
                _ => Self::Int8,
            },
            Value::String(_) => Self::Text,
            Value::Array(_) | Value::Object(_) => Self::Jsonb,
        })
    }

    /// The one type for two values of a column: integers widen, other mixes have none.
    fn widen(self, other: Self) -> Option<Self> {
        match (self, other) {
            (a, b) if a == b => Some(a),
            (Self::Int4 | Self::Int8, Self::Int4 | Self::Int8) => Some(Self::Int8),
            (Self::Int4 | Self::Int8 | Self::Float8, Self::Int4 | Self::Int8 | Self::Float8) => {
                Some(Self::Float8)
            }
            _ => None,
        }
    }

    /// The text form of `value` in this type. `None` when the value does not fit the type.
    fn text(self, value: &Value) -> Option<String> {
        match (self, value) {
            (Self::Int4, Value::Number(n)) => {
                n.as_i64().and_then(|i| i32::try_from(i).ok()).map(|i| i.to_string())
            }
            (Self::Int8, Value::Number(n)) => n.as_i64().map(|i| i.to_string()),
            (Self::Float8 | Self::Numeric, Value::Number(n)) => Some(n.to_string()),
            (Self::Bool | Self::Text, Value::Bool(b)) => Some(if *b { "t" } else { "f" }.into()),
            (Self::Text, Value::String(s)) => Some(s.clone()),
            (Self::Text | Self::Jsonb, other) => Some(other.to_string()),
            (Self::Numeric, Value::String(s)) if is_decimal(s) => Some(s.clone()),
            (Self::Timestamptz, Value::String(s)) => {
                timestamptz_micros(s).and_then(timestamp_text).map(|text| text + "+00")
            }
            (Self::Timestamp, Value::String(s)) => timestamp_micros(s).and_then(timestamp_text),
            _ => None,
        }
    }
}

/// The columns, column types, and text rows of a Postgres answer object.
pub(crate) type PgTable = (Vec<String>, Vec<PgType>, Vec<Vec<Option<String>>>);

pub(crate) fn pg_table(
    obj: &Map<String, Value>,
    columns: Vec<String>,
    rows: &[&Vec<Value>],
) -> Result<PgTable, RecordError> {
    let fixed = fixed_types(obj.get("types"), columns.len())?;
    let mut types = Vec::with_capacity(columns.len());
    for (i, name) in columns.iter().enumerate() {
        let mut found = fixed[i];
        if found.is_none() {
            for value in rows.iter().filter_map(|row| PgType::of(&row[i])) {
                found = Some(match found {
                    None => value,
                    Some(t) => t.widen(value).ok_or_else(|| {
                        let (a, b) = (t.name(), value.name());
                        let why = format!("column {name:?} mixes {a} and {b}, set it in \"types\"");
                        RecordError::invalid("answer.rows", why)
                    })?,
                });
            }
        }
        types.push(found.unwrap_or(PgType::Text));
    }
    let mut text_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let cells = row.iter().zip(&types).zip(&columns).map(|((value, ty), name)| {
            if value.is_null() {
                return Ok(None);
            }
            ty.text(value).map(Some).ok_or_else(|| {
                let why = format!("column {name:?}: {value} does not fit {}", ty.name());
                RecordError::invalid("answer.rows", why)
            })
        });
        text_rows.push(cells.collect::<Result<_, _>>()?);
    }
    Ok((columns, types, text_rows))
}

/// The `"types"` list: one type name or `null` (infer it) per column.
fn fixed_types(value: Option<&Value>, columns: usize) -> Result<Vec<Option<PgType>>, RecordError> {
    let Some(value) = value else { return Ok(vec![None; columns]) };
    let names: Vec<&str> = PgType::ALL.iter().map(|t| t.name()).collect();
    let bad = |what: String| {
        let names = names.join(", ");
        RecordError::invalid("answer.types", format!("{what}: use one of {names}, or null"))
    };
    let list = value
        .as_array()
        .filter(|l| l.len() == columns)
        .ok_or_else(|| bad(format!("expected an array with one entry per column ({columns})")))?;
    list.iter()
        .map(|entry| match entry {
            Value::Null => Ok(None),
            Value::String(s) => PgType::ALL
                .into_iter()
                .find(|t| t.name() == s)
                .map(Some)
                .ok_or_else(|| bad(format!("{s:?} is not a type"))),
            other => Err(bad(format!("{other} is not a type name"))),
        })
        .collect()
}

/// True for a plain decimal (`-12.50`, `3`, `.5`) or `NaN`: the forms that Postgres accepts for a
/// `numeric` and that replay can encode in binary.
fn is_decimal(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    text == "NaN"
        || (!(int.is_empty() && frac.is_empty())
            && int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit()))
}

/// Microseconds from 1970-01-01 to 2000-01-01 UTC, the Postgres epoch.
const PG_EPOCH_MICROS: i128 = 946_684_800_000_000;

/// Microseconds since 2000-01-01 UTC (the binary `timestamptz`) of an RFC 3339 time such as
/// `2026-01-05T10:00:00Z`, `2026-01-05 10:00:00.25+02:00`, or `2026-01-05 10:00:00+00`. A finer
/// fraction is refused,
/// because Postgres keeps microseconds.
#[must_use]
pub fn timestamptz_micros(text: &str) -> Option<i64> {
    let mut rfc = text.to_owned();
    if rfc.as_bytes().get(10) == Some(&b' ') {
        rfc.replace_range(10..11, "T");
    }
    // The text form that Postgres sends (and answers store) has an hour-only offset: `+00`.
    if rfc.len() > 3 && matches!(rfc.as_bytes()[rfc.len() - 3], b'+' | b'-') {
        rfc.push_str(":00");
    }
    let nanos = OffsetDateTime::parse(&rfc, &Rfc3339).ok()?.unix_timestamp_nanos();
    (nanos % 1000 == 0).then(|| i64::try_from(nanos / 1000 - PG_EPOCH_MICROS).ok())?
}

/// Microseconds since 2000-01-01 (the binary `timestamp`) of a time with no offset, such as
/// `2026-01-05T10:00:00` or `2026-01-05 10:00:00.25`. An offset is refused: Postgres ignores it in
/// this type, so the column would not hold the instant that the text names.
#[must_use]
pub fn timestamp_micros(text: &str) -> Option<i64> {
    timestamptz_micros(&format!("{text}Z"))
}

/// The text form of a `timestamp` that Postgres sends with the ISO `DateStyle`, which replay
/// reports: `2026-01-05 10:00:00.25`. A `timestamptz` adds `+00`, for `TimeZone` UTC.
#[must_use]
pub fn timestamp_text(micros: i64) -> Option<String> {
    let at =
        OffsetDateTime::from_unix_timestamp_nanos((i128::from(micros) + PG_EPOCH_MICROS) * 1000)
            .ok()?;
    let (date, (h, m, s)) = (at.date(), at.to_hms());
    let mut out = format!("{date} {h:02}:{m:02}:{s:02}");
    if at.microsecond() != 0 {
        out.push_str(format!(".{:06}", at.microsecond()).trim_end_matches('0'));
    }
    Some(out)
}
