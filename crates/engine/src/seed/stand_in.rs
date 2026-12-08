//! Stand-ins: the values that the seed writes where the capture holds no
//! value of the column type (decision 319). Each is valid for the type,
//! differs for each row in a unique key, and is the same for one original.
//! A mask is its own stand-in: redaction makes it from a keyed HMAC of the
//! original, and the app's query parameters carry the same mask.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::write::{ident, table_ident};
use super::{Column, Schema, Table, key_text, unique_keys};
use crate::redact::is_masked;

/// The rows of each table by their primary key, as `Plan::seeded` holds them.
pub(super) type Rows = BTreeMap<String, BTreeMap<Vec<String>, Map<String, Value>>>;

/// A foreign key of the seeded schema, from `SCHEMA_QUERY`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub references: String,
    pub referenced: Vec<String>,
    /// The constraint as `pg_get_constraintdef` gives it.
    pub definition: String,
}

/// The value forms of a stand-in. `Number` holds the largest value of the
/// type. `Fixed` is a type with no value for each row (a boolean, an enum,
/// JSON, an array), so the typed zero stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    Text,
    Number(u64),
    Uuid,
    Date,
    Timestamp,
    Inet,
    Bytes,
    Fixed,
}

/// The largest whole number that a JSON reader holds without loss.
pub(super) const SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The form of a Postgres type, as `format_type` gives it.
pub(super) fn postgres_form(kind: &str) -> Form {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    match kind {
        _ if kind.ends_with("[]") => Form::Fixed,
        _ if starts(&["text", "character", "citext", "name", "bpchar", "varchar"]) => Form::Text,
        _ if starts(&["smallint"]) => Form::Number(i16::MAX as u64),
        _ if starts(&["integer"]) => Form::Number(i32::MAX as u64),
        _ if starts(&["numeric"]) => Form::Number(decimal_max(kind)),
        _ if starts(&["bigint", "real", "double", "money"]) => Form::Number(SAFE_INTEGER),
        "uuid" => Form::Uuid,
        "date" => Form::Date,
        _ if starts(&["timestamp"]) => Form::Timestamp,
        "inet" | "cidr" => Form::Inet,
        "bytea" => Form::Bytes,
        _ => Form::Fixed,
    }
}

/// The largest whole number of `numeric(p, s)` or `decimal(p, s)`.
pub(super) fn decimal_max(kind: &str) -> u64 {
    let digits = kind.split(['(', ')']).nth(1).unwrap_or("15");
    let mut parts = digits
        .split(',')
        .map(|part| part.trim().parse::<u32>().unwrap_or(0));
    let whole = parts
        .next()
        .unwrap_or(15)
        .saturating_sub(parts.next().unwrap_or(0));
    10_u64.pow(whole.min(15)) - 1
}

/// The `n`th stand-in of a form, from 1, or `None` past the range of the form.
pub(super) fn nth(form: Form, n: u64) -> Option<Value> {
    Some(match form {
        Form::Text => json!(format!("reproit-stand-in-{n}")),
        Form::Number(max) => json!(Some(n).filter(|n| *n <= max)?),
        Form::Uuid => json!(format!("00000000-0000-4000-8000-{n:012x}")),
        Form::Date | Form::Timestamp => {
            let year = 1970 + Some(n).filter(|n| *n < 8000)?;
            let time = if form == Form::Date { "" } else { " 00:00:00" };
            json!(format!("{year}-01-01{time}"))
        }
        Form::Inet => {
            let n = Some(n).filter(|n| *n < 1 << 24)?;
            json!(format!("10.{}.{}.{}", n >> 16, n >> 8 & 255, n & 255))
        }
        Form::Bytes => json!(format!("\\x{n:016x}")),
        Form::Fixed => return None,
    })
}

/// The stand-ins of the unread `NOT NULL` columns with no default that a
/// unique key holds, for each seeded row. A column of no other key keeps its
/// typed zero: a zero is valid, and no key needs it to differ.
pub(super) fn unread(schema: &Schema, seeded: &Rows, form: fn(&str) -> Form) -> Rows {
    let mut stand_ins = Rows::new();
    for (name, rows) in seeded {
        let Some(table) = schema.tables.get(name) else {
            continue;
        };
        for column in keyed_columns(table) {
            let kind = form(&column.type_name);
            let held: BTreeSet<String> = rows
                .values()
                .filter_map(|row| key_text(row.get(&column.name)?))
                .collect();
            let mut n = 0_u64;
            for (key, _) in rows
                .iter()
                .filter(|(_, row)| !row.contains_key(&column.name))
            {
                let value = loop {
                    n += 1;
                    match nth(kind, n) {
                        Some(value) if key_text(&value).is_some_and(|t| held.contains(&t)) => {}
                        other => break other,
                    }
                };
                let Some(value) = value else { break };
                let row = stand_ins
                    .entry(name.clone())
                    .or_default()
                    .entry(key.clone());
                row.or_default().insert(column.name.clone(), value);
            }
        }
    }
    stand_ins
}

/// The columns of a unique key that the seed must fill when no read gave them.
fn keyed_columns(table: &Table) -> impl Iterator<Item = &Column> {
    let keyed: BTreeSet<&String> = unique_keys(table).into_iter().flatten().collect();
    let filled = |c: &&Column| c.not_null && !c.has_default && !c.generated;
    (table.columns.iter()).filter(move |c| filled(c) && keyed.contains(&c.name))
}

/// The Postgres statements that make `text` each column whose type cannot
/// hold a mask that the seed or a replayed insert writes there, and each
/// column that a foreign key joins to it. Such a foreign key is dropped and
/// made again, because Postgres keeps none between `text` and `uuid`.
pub(super) fn retyped(
    schema: &Schema,
    seeded: &Rows,
    made: &[(String, Map<String, Value>)],
) -> String {
    let typed = |t: &String, c: &String| schema.tables.get(t).is_some_and(|t| needs_text(t, c));
    let mut columns = BTreeSet::new();
    let seeded = seeded
        .iter()
        .flat_map(|(t, rows)| rows.values().map(move |r| (t, r)));
    for (name, row) in seeded.chain(made.iter().map(|(t, row)| (t, row))) {
        let masked =
            |(c, v): &(&String, &Value)| v.as_str().is_some_and(is_masked) && typed(name, c);
        columns.extend(
            row.iter()
                .filter(masked)
                .map(|(c, _)| (name.clone(), c.clone())),
        );
    }
    let (mut drop, mut sql, mut add) = (String::new(), String::new(), String::new());
    for (table, key) in joined(schema, &mut columns) {
        let (table, name, def) = (table_ident(table), ident(&key.name), &key.definition);
        let _ = writeln!(drop, "ALTER TABLE {table} DROP CONSTRAINT {name};");
        let _ = writeln!(add, "ALTER TABLE {table} ADD CONSTRAINT {name} {def};");
    }
    let mut by_table: BTreeMap<&String, Vec<String>> = BTreeMap::new();
    for (table, column) in columns.iter().filter(|(t, c)| typed(t, c)) {
        let clause = format!("ALTER COLUMN {} TYPE text", ident(column));
        by_table.entry(table).or_default().push(clause);
    }
    for (table, clauses) in by_table {
        let (table, clauses) = (table_ident(table), clauses.join(", "));
        let _ = writeln!(sql, "ALTER TABLE {table} {clauses};");
    }
    drop + &sql + &add
}

/// True when `column` of `table` cannot hold the text of a mask and the seed
/// does not widen it already (decisions 296 and 297).
fn needs_text(table: &Table, column: &str) -> bool {
    let Some(column) = table.columns.iter().find(|c| c.name == column) else {
        return false;
    };
    let kind = column.type_name.as_str();
    let json = kind == "json" || kind == "jsonb";
    column.widen.is_none() && !json && !matches!(postgres_form(kind), Form::Text | Form::Fixed)
}

/// Adds to `columns` each column that a foreign key joins to one of them,
/// until no column is added. Gives those foreign keys with their tables.
fn joined<'a>(
    schema: &'a Schema,
    columns: &mut BTreeSet<(String, String)>,
) -> Vec<(&'a String, &'a ForeignKey)> {
    let keys = |(name, table): (&'a String, &'a Table)| {
        (table.foreign_keys.iter().flatten()).map(move |key| (name, key))
    };
    let all: Vec<(&String, &ForeignKey)> = schema.tables.iter().flat_map(keys).collect();
    let mut touched = BTreeSet::new();
    // Each pass adds a column or ends, so the loop is bounded by the columns.
    loop {
        let before = columns.len();
        for (index, (table, key)) in all.iter().enumerate() {
            for (from, to) in key.columns.iter().zip(&key.referenced) {
                let from = ((*table).clone(), from.clone());
                let to = (key.references.clone(), to.clone());
                if columns.contains(&from) || columns.contains(&to) {
                    touched.insert(index);
                    columns.insert(from);
                    columns.insert(to);
                }
            }
        }
        if columns.len() == before {
            break;
        }
    }
    touched.into_iter().map(|index| all[index]).collect()
}

#[cfg(test)]
mod tests;
