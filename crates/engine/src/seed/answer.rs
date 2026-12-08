//! Rows that a developer gives with `--answer` for a read that seeded replay
//! stopped at (decision 178).

use std::collections::BTreeSet;

use reproit_record::Call;
use serde_json::{Value, json};

use super::{Table, items, same_key, sql_of, verb};

/// True when a read can take rows as an answer: a `SELECT`, or a `WITH`
/// query. Seeded replay runs a write against the seeded rows.
pub fn answerable_read(call: &Call) -> bool {
    let sql = (call.statement()).and_then(|(system, ..)| sql_of(call, system));
    sql.is_some_and(|(sql, _)| matches!(verb(&sql).as_str(), "select" | "with"))
}

/// Checks the answer rows and gives the result to store. The rows get their
/// origins, so `Recorded::of` seeds them like rows that a read returned. Each
/// row must hold the primary key, and no two rows may have the same key. The
/// seeded database, not this check, shows that the rows match the query: the
/// read is proven only when its live result holds each row (decision 293).
/// No row says that no row matches, which the live result must show too
/// (decision 304).
pub fn answer_rows(table: &Table, call: &Call, result: &Value) -> Result<Value, String> {
    if !answerable_read(call) {
        let why = "a write takes no answer: seeded replay runs it against the seeded rows";
        return Err(why.into());
    }
    let name = &table.name;
    let rows = items(&result["ok"]["rows"]);
    let pk = table.primary_key.as_deref().unwrap_or_default();
    if pk.is_empty() && !rows.is_empty() {
        let why = format!("the answer needs rows of {name}, a table with a primary key");
        return Err(why);
    }
    let columns = table.columns.iter().filter(|c| !c.generated);
    let columns: BTreeSet<&str> = columns.map(|c| c.name.as_str()).collect();
    let mut names = BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        let row = (row.as_object()).ok_or_else(|| format!("row {index} is not an object"))?;
        if let Some(column) = row.keys().find(|c| !columns.contains(c.as_str())) {
            let list = columns.iter().copied().collect::<Vec<_>>().join(", ");
            let why = format!("row {index}: {name} has no column {column} (it has {list})");
            return Err(why);
        }
        if let Some(column) = pk.iter().find(|c| row.get(*c).is_none_or(Value::is_null)) {
            let why = format!("row {index} has no value for the primary key column {column}");
            return Err(why);
        }
        let mut earlier = rows[..index].iter().filter_map(Value::as_object);
        if earlier.any(|other| same_key(table, other, row)) {
            let reason = format!("row {index} has the key of an earlier row of the answer");
            return Err(reason);
        }
        names.extend(row.keys());
    }
    let origin = |c: &String| json!({"name": c, "table": name, "column": c});
    let origins: Vec<Value> = names.into_iter().map(origin).collect();
    Ok(json!({"ok": {"rows": rows, "origins": origins}}))
}
