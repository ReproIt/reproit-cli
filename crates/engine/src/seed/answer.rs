//! Rows that a developer gives with `--answer` for a read that seeded replay
//! stopped at (decision 178).

use std::collections::BTreeSet;

use reproit_record::{Call, Capture};
use serde_json::{Map, Value, json};

use super::{Recorded, Table, addresses, items, key_text, postgres, same_key, verb};

/// True when a read can take rows as an answer: a `SELECT`, or a `WITH`
/// query. Seeded replay runs a write against the seeded rows.
pub fn answerable_read(call: &Call) -> bool {
    postgres(call).is_some_and(|(sql, _)| matches!(verb(sql).as_str(), "select" | "with"))
}

/// Checks the answer rows and gives the result to store. The rows get their
/// origins, so `Recorded::of` seeds them like rows that a read returned. Each
/// row must hold the primary key, no row may have the key of a row that the
/// capture read or made, and some row must have the key the query asks for.
pub fn answer_rows(
    capture: &Capture,
    table: &Table,
    call: &Call,
    result: &Value,
) -> Result<Value, String> {
    let (Some((_, params)), true) = (postgres(call), answerable_read(call)) else {
        return Err(
            "a write takes no answer: seeded replay runs it against the seeded rows".into(),
        );
    };
    let name = &table.name;
    let rows = items(&result["ok"]["rows"]);
    let pk = table.primary_key.as_deref().unwrap_or_default();
    if pk.is_empty() || rows.is_empty() {
        return Err(format!(
            "the answer needs rows of {name}, a table with a primary key"
        ));
    }
    let columns = table.columns.iter().filter(|c| !c.generated);
    let columns: BTreeSet<&str> = columns.map(|c| c.name.as_str()).collect();
    let recorded = Recorded::of(capture);
    let others = recorded.created.iter().chain(&recorded.answered);
    let others = others.filter(|(t, _)| t == name).map(|(_, r)| r.clone());
    let known: Vec<Map<String, Value>> = recorded.reads_of(table).chain(others).collect();
    let params: BTreeSet<String> = params.iter().filter_map(key_text).collect();
    let is_param = |value: &Value| key_text(value).is_some_and(|v| params.contains(&v));
    let mut addressed = false;
    for (index, row) in rows.iter().enumerate() {
        let row = row
            .as_object()
            .ok_or_else(|| format!("row {index} is not an object"))?;
        if let Some(column) = row.keys().find(|c| !columns.contains(c.as_str())) {
            let list = columns.iter().copied().collect::<Vec<_>>().join(", ");
            return Err(format!(
                "row {index}: {name} has no column {column} (it has {list})"
            ));
        }
        if let Some(column) = pk.iter().find(|c| row.get(*c).is_none_or(Value::is_null)) {
            return Err(format!(
                "row {index} has no value for the primary key column {column}"
            ));
        }
        let mut earlier = known
            .iter()
            .chain(rows[..index].iter().filter_map(Value::as_object));
        if earlier.any(|other| same_key(table, other, row)) {
            return Err(format!(
                "row {index} has the key of a row that the capture read, made, or answered. An \
                 answer never hides a recorded row"
            ));
        }
        addressed |= addresses(table, row, &is_param);
    }
    if !addressed {
        return Err(format!(
            "no row has the key of {name} that the query asks for"
        ));
    }
    let names: BTreeSet<&String> = rows
        .iter()
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .collect();
    let origin = |c: &String| json!({"name": c, "table": name, "column": c});
    let origins: Vec<Value> = names.into_iter().map(origin).collect();
    Ok(json!({"ok": {"rows": rows, "origins": origins}}))
}
