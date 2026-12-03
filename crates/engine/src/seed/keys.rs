//! Where a read row goes when it does not return its primary key (decision
//! 183). A query can find a row by its key and not select the key:
//! `SELECT price_cents FROM products WHERE sku = $1`. Every returned row
//! then holds the parameter in `sku`, so the parameter gives the key. A row
//! that a query found by another unique key (`WHERE email = $1`) takes the
//! primary key of a recorded row with the same unique key. A row with
//! neither is not seeded, and a replay that reads it again is `incomplete`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::{Schema, Table, key_text, seed_value, unique_keys};

/// One table row from one result row of a recorded read.
#[derive(Clone, Debug)]
pub(super) struct Read {
    pub table: String,
    /// The values that the row returned.
    pub columns: Map<String, Value>,
    /// The parameters that the query bound with `column = $n`, by column.
    pub bound: Map<String, Value>,
    /// The call key of the read, so a replay can name it.
    pub call_key: String,
}

impl Read {
    /// The row, with the bound value of each unique key column of `table`
    /// that it did not return.
    pub fn keyed(&self, table: Option<&Table>) -> Map<String, Value> {
        with_bound(table, self.columns.clone(), &self.bound)
    }
}

/// The parameter values that a one-table read binds with `column = $n`.
pub(super) fn bound(sql: &str, params: &[Value]) -> Map<String, Value> {
    let pairs = crate::redact::sql::equal_bindings(sql).into_iter();
    let value =
        |(index, column): (usize, &str)| Some((column.to_owned(), seed_value(params.get(index)?)));
    pairs.filter_map(value).collect()
}

/// `row` with each value of `bound` whose column is in a unique key of
/// `table`. Only key columns get a bound value: they identify the row, and
/// an equal key is the same value. Postgres folds an unquoted name to
/// lowercase, so a bound name also matches its lowercase form.
pub(super) fn with_bound(
    table: Option<&Table>,
    mut row: Map<String, Value>,
    bound: &Map<String, Value>,
) -> Map<String, Value> {
    let Some(table) = table else {
        return row;
    };
    let keys = unique_keys(table);
    let columns: Vec<&String> = keys.iter().flat_map(|key| key.iter()).collect();
    for (name, value) in bound {
        let lower = name.to_ascii_lowercase();
        let column = columns.iter().find(|c| **c == name || ***c == lower);
        if let Some(column) = column {
            row.entry((*column).clone())
                .or_insert_with(|| value.clone());
        }
    }
    row
}

/// The unique keys that a row holds in full, as (columns, values).
fn held(table: &Table, row: &Map<String, Value>) -> Vec<(Vec<String>, Vec<String>)> {
    let values = |key: &[String]| -> Option<Vec<String>> {
        key.iter().map(|c| key_text(row.get(c)?)).collect()
    };
    let keys = unique_keys(table).into_iter().filter(|key| !key.is_empty());
    keys.filter_map(|key| Some((key.to_vec(), values(key)?)))
        .collect()
}

/// A table, the columns of one of its unique keys, and their values.
type UniqueKey = (String, Vec<String>, Vec<String>);

/// For each unique key that a recorded row holds: the primary key of the
/// row, when a recorded row gave it.
#[derive(Clone, Debug, Default)]
pub(super) struct KeyIndex(BTreeMap<UniqueKey, Option<Vec<String>>>);

impl KeyIndex {
    pub fn add(&mut self, schema: &Schema, table: &str, row: &Map<String, Value>) {
        let Some(definition) = schema.tables.get(table) else {
            return;
        };
        let primary = schema.row_key(table, row);
        for (columns, values) in held(definition, row) {
            let entry = self.0.entry((table.to_owned(), columns, values));
            let entry = entry.or_default();
            if entry.is_none() {
                entry.clone_from(&primary);
            }
        }
    }

    /// True when a row with a unique key of `row` was added.
    pub fn holds(&self, schema: &Schema, table: &str, row: &Map<String, Value>) -> bool {
        let Some(definition) = schema.tables.get(table) else {
            return false;
        };
        let mut keys = held(definition, row).into_iter();
        keys.any(|(columns, values)| self.0.contains_key(&(table.to_owned(), columns, values)))
    }

    /// The primary key of `row`: its own, or that of a row added with one
    /// of its unique keys.
    pub fn primary(
        &self,
        schema: &Schema,
        table: &str,
        row: &Map<String, Value>,
    ) -> Option<Vec<String>> {
        if let Some(own) = schema.row_key(table, row) {
            return Some(own);
        }
        let definition = schema.tables.get(table)?;
        held(definition, row)
            .into_iter()
            .find_map(|(columns, values)| self.0.get(&(table.to_owned(), columns, values))?.clone())
    }
}
