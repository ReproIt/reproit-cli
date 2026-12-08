//! Rows that a developer gives with `--answer` for a read that seeded replay
//! stopped at (decision 178).

use std::collections::BTreeSet;

use reproit_record::{Call, Capture, Effect, System};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Table, items, ok_of, same_key, sql_of, verb};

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

/// Seeded replay: the answered reads that the SDK takes from the capture
/// instead of the seeded server, as the JSON of `Served` (decision 314).
pub const ENV_SEEDED_SERVED: &str = "REPROIT_SEEDED_SERVED";

/// The answered SQL reads with a computed column, by operation and call key.
/// The seeded database cannot check such an answer, because the capture holds
/// only part of the rows that the column is computed over. So the answer is
/// the result of the read, as an http answer is (decision 314).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Served {
    pub calls: Vec<(String, String)>,
}

impl Served {
    /// The served reads of `capture`, or none.
    pub fn of(capture: &Capture) -> Option<Served> {
        let mut calls = Vec::new();
        for operation in capture.operations() {
            let served = operation.effects.iter().filter(|e| serves(e));
            calls.extend(served.map(|e| (operation.id.to_string(), e.call_key.clone())));
        }
        (!calls.is_empty()).then_some(Served { calls })
    }

    /// True when the SDK takes `call` of `operation` from the capture.
    pub fn holds(&self, operation: &str, call: &Call) -> bool {
        let key = call.key();
        (self.calls.iter()).any(|(at, served)| at == operation && *served == key)
    }
}

/// True for an answered SQL read whose result has a computed column: replay
/// serves its result, and its rows are not seed state (decision 314).
pub fn serves(effect: &Effect) -> bool {
    let sql = matches!(
        effect.call.statement(),
        Some((System::Postgres | System::Mysql, ..))
    );
    let answered = sql && effect.is_answer() && effect.result().get("ok").is_some();
    answered && computed(&ok_of(&effect.call, effect.result()))
}

/// True when a column of a SQL result has no source table (decision 96).
pub(super) fn computed(result: &Value) -> bool {
    items(&result["origins"])
        .iter()
        .any(|o| o["table"].is_null())
}

/// Checks the result rows of an answer for a read with a computed column, and
/// gives the result to store: the live result of the read with these rows. Each
/// row holds each column of the live result, and no other. A value is null or
/// has the JSON type of the column (decision 314).
pub fn answer_result(live: &Value, call: &Call, result: &Value) -> Result<Value, String> {
    if !answerable_read(call) {
        let why = "a write takes no answer: seeded replay runs it against the seeded rows";
        return Err(why.into());
    }
    let columns = result_columns(live);
    let shown = || {
        let each = columns
            .iter()
            .map(|(c, class)| format!("{c} ({})", class.unwrap_or("any")));
        each.collect::<Vec<_>>().join(", ")
    };
    let rows = items(&result["ok"]["rows"]);
    for (index, row) in rows.iter().enumerate() {
        let row = (row.as_object()).ok_or_else(|| format!("row {index} is not an object"))?;
        if let Some(column) = row.keys().find(|c| !columns.iter().any(|(n, _)| n == *c)) {
            return Err(format!(
                "row {index}: the result has no column {column} (it has {})",
                shown()
            ));
        }
        for (column, class) in &columns {
            let value = row.get(column).ok_or_else(|| {
                format!(
                    "row {index} has no value for the column {column} (the result has {})",
                    shown()
                )
            })?;
            if let Some(class) = class.filter(|c| !value.is_null() && type_class(value) != *c) {
                return Err(format!(
                    "row {index}: the column {column} holds a {class}, not {value}"
                ));
            }
        }
    }
    let mut stored = live.clone();
    let count = Value::from(rows.len());
    stored["rows"] = Value::Array(rows.to_vec());
    for counted in ["rowCount", "rows_affected"] {
        if stored.get(counted).is_some_and(|c| !c.is_null()) {
            stored[counted] = count.clone();
        }
    }
    Ok(json!({ "ok": stored }))
}

/// The columns of a live SQL result in order, each with the JSON type of its
/// values when the result shows it.
pub fn result_columns(live: &Value) -> Vec<(String, Option<&'static str>)> {
    let origins = items(&live["origins"]);
    let fields = items(&live["fields"]);
    let named = if origins.is_empty() { fields } else { origins };
    let mut columns: Vec<(String, Option<&'static str>)> = Vec::new();
    for (index, column) in named.iter().enumerate() {
        let Some(name) = column["name"].as_str() else {
            continue;
        };
        let values = items(&live["rows"]).iter().map(|row| &row[name]);
        let shown = values.filter(|v| !v.is_null()).map(type_class).next();
        let typed = fields
            .get(index)
            .and_then(|f| postgres_class(&f["dataTypeID"]));
        if !columns.iter().any(|(n, _)| n == name) {
            columns.push((name.to_owned(), shown.or(typed)));
        }
    }
    columns
}

fn type_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The JSON type that `pg` gives a Postgres type with no row to show it:
/// `bool`, and the integer and float types that fit a JavaScript number.
fn postgres_class(oid: &Value) -> Option<&'static str> {
    match oid.as_u64()? {
        16 => Some("boolean"),
        21 | 23 | 26 | 700 | 701 => Some("number"),
        25 | 1042 | 1043 => Some("string"),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
