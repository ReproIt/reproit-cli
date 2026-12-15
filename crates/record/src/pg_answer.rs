//! The column types of a Postgres `--answer`. Replay sends each column with a real type OID, so
//! drivers parse numbers as numbers and booleans as booleans. A type comes from the optional
//! `"types"` list, else from the JSON values of the column, else it is `text`.

use serde_json::{Map, Value};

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
}

impl PgType {
    pub const ALL: [Self; 6] =
        [Self::Int4, Self::Int8, Self::Float8, Self::Bool, Self::Text, Self::Jsonb];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Int4 => "int4",
            Self::Int8 => "int8",
            Self::Float8 => "float8",
            Self::Bool => "bool",
            Self::Text => "text",
            Self::Jsonb => "jsonb",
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
            (Self::Float8, Value::Number(n)) => Some(n.to_string()),
            (Self::Bool | Self::Text, Value::Bool(b)) => Some(if *b { "t" } else { "f" }.into()),
            (Self::Text, Value::String(s)) => Some(s.clone()),
            (Self::Text | Self::Jsonb, other) => Some(other.to_string()),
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
