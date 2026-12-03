//! Reads that can reach no row the capture never read, although no seeded
//! row has their key (decision 186). Decision 96 asks of each live read of
//! a table that the capture read only in part that a parameter is a unique
//! key of a seeded row. A long-running process carries earlier, unrelated
//! requests in the prefix, and trial 13 found one there that read by a null
//! key. These reads fail that rule and still can read no unread row:
//! - A recorded read that replay makes again at its place, with the same
//!   result. The app then saw what production gave it.
//! - A term `column = $n` with a null parameter. `= NULL` is never true, so
//!   the read matches no row.
//! - A term whose parameter Postgres cannot convert to the column type. The
//!   statement fails when the parameter is bound, before it reads a row.
//! - A read by a full unique key that a recorded read found absent before
//!   any write of the capture. The seeded database then lacks no row with
//!   that key.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Call, Capture, Effect, OperationId};
use serde_json::Value;

use super::{Schema, Table, clause_value, key_text, unique_keys, words};
use crate::redact::is_masked;
use crate::redact::sql::{Filter, filter};
use crate::serve::SeededCall;
use crate::turns::state_of;

/// The recorded result of each `SELECT`, by operation and call key, in the
/// order of its effects. An answered read is not a recording.
#[derive(Clone, Debug, Default)]
pub(super) struct Results(BTreeMap<(String, String), Vec<Value>>);

impl Results {
    pub fn of(capture: &Capture) -> Results {
        let mut results = Results::default();
        for operation in capture.operations() {
            for effect in operation
                .effects
                .iter()
                .filter(|e| is_select(e) && !e.answered)
            {
                let key = (operation.id.to_string(), effect.call.key());
                let list = results.0.entry(key).or_default();
                list.push(state_of(&effect.result));
            }
        }
        results
    }

    /// True when `live` is the `nth` call with its key in its operation, a
    /// `SELECT`, and gives the result that the recording holds there.
    pub fn same_as_recorded(&self, live: &SeededCall, nth: usize) -> bool {
        let key = (live.operation_id.to_string(), live.call.key());
        let recorded = self.0.get(&key).and_then(|list| list.get(nth));
        recorded.is_some_and(|recorded| *recorded == state_of(&live.result))
    }
}

/// Counts the database calls of each operation by call key, so each live
/// call meets the recorded call at the same place.
#[derive(Default)]
pub(super) struct Places(BTreeMap<(OperationId, String), usize>);

impl Places {
    /// The place of `live` among the earlier live calls with its key.
    pub fn next(&mut self, live: &SeededCall) -> usize {
        let count = self.0.entry((live.operation_id.clone(), live.call.key()));
        let count = count.or_default();
        *count += 1;
        *count - 1
    }
}

fn is_select(effect: &Effect) -> bool {
    matches!(&effect.call, Call::Database { sql, .. } if starts_with_select(sql))
}

fn starts_with_select(sql: &str) -> bool {
    words(sql).first().is_some_and(|word| word == "select")
}

/// True when a one-table `SELECT` can return no row and read no row: a
/// term that every row must meet has a null parameter, or a parameter that
/// the column type refuses.
pub(super) fn matches_no_row(schema: &Schema, sql: &str, params: &[Value]) -> bool {
    let Some(filter) = filter(sql) else {
        return false;
    };
    let table = table_of(schema, &filter);
    filter.terms.iter().any(|&(index, column)| {
        let Some(param) = params.get(index) else {
            return false;
        };
        let kind = table.and_then(|table| column_type(table, column));
        param.is_null() || kind.is_some_and(|kind| refused(kind, param))
    })
}

/// The table of a filter: `public.t` is `t`. A name with no exact match
/// takes the lowercase one, as Postgres folds a name that is not quoted.
fn table_of<'a>(schema: &'a Schema, filter: &Filter) -> Option<&'a Table> {
    let name = match filter.table.as_slice() {
        [table] | ["public", table] => (*table).to_owned(),
        [space, table] => format!("{space}.{table}"),
        _ => return None,
    };
    let tables = &schema.tables;
    tables
        .get(&name)
        .or_else(|| tables.get(&name.to_ascii_lowercase()))
}

fn column_name<'a>(table: &'a Table, column: &str) -> Option<&'a str> {
    let lower = column.to_ascii_lowercase();
    let found = table.columns.iter().find(|c| c.name == column);
    let found = found.or_else(|| table.columns.iter().find(|c| c.name == lower));
    found.map(|c| c.name.as_str())
}

fn column_type<'a>(table: &'a Table, column: &str) -> Option<&'a str> {
    let name = column_name(table, column)?;
    let found = table.columns.iter().find(|c| c.name == name);
    found.map(|c| c.type_name.as_str())
}

/// True when Postgres refuses `param` for a column of type `kind` before it
/// reads a row. Only sure cases count: an integer from text with no digit
/// and a UUID that does not have the UUID form. A text parameter (Node.js
/// `pg`) fails in the type's input function, and a typed one (Rust) has no
/// `=` operator with the column type. A number for an integer column can
/// compare as a `numeric`, and a mask stands for a value that the app had,
/// so neither counts.
fn refused(kind: &str, param: &Value) -> bool {
    match (kind, param) {
        (_, Value::String(text)) if is_masked(text) => false,
        ("smallint" | "integer" | "bigint", Value::String(text)) => {
            !text.bytes().any(|b| b.is_ascii_digit())
        }
        ("uuid", Value::String(text)) => !uuid_form(text),
        ("smallint" | "integer" | "bigint", Value::Bool(_))
        | ("uuid", Value::Number(_) | Value::Bool(_)) => true,
        _ => false,
    }
}

/// True when `text` can be a UUID for Postgres: 32 hex digits, maybe with
/// `-` and braces. Text with fewer or more digits, or another character, is
/// refused.
fn uuid_form(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_hexdigit() || matches!(c, '-' | '{' | '}');
    let digits = text.chars().filter(char::is_ascii_hexdigit).count();
    text.chars().all(allowed) && digits == 32
}

/// A table, the columns of one of its unique keys, and their values.
type Key = (String, Vec<String>, Vec<String>);

/// The recorded `SELECT`s that found no row and finished before any write
/// of the capture could start, as (SQL, parameters). Before that first
/// write, no operation of the capture can have removed a row (by a delete,
/// a cascade, or a trigger), so an empty result shows the seeded state.
/// The startup runs before the seed in both places, so it does not count.
/// A capture without times gives none.
pub(super) fn empty_reads(capture: &Capture) -> Vec<(String, Vec<Value>)> {
    let startup = OperationId::startup();
    let driven = || capture.operations().filter(|op| op.id != startup);
    let writes = driven().flat_map(|op| {
        let start = op.span.map_or(0, |span| span.start_us);
        let writes = op.effects.iter().filter(|e| is_write(e));
        writes.map(move |_| start)
    });
    let first_write = writes.min();
    let before = |effect: &&Effect| {
        let at = effect.at_us;
        at.is_some_and(|at| first_write.is_none_or(|write| at < write))
    };
    let effects = driven().flat_map(|op| &op.effects);
    let empty = effects.filter(|e| is_select(e) && !e.answered && found_nothing(e));
    let reads = empty
        .filter(before)
        .filter_map(|effect| match &effect.call {
            Call::Database { sql, params } => Some((sql.clone(), params.clone())),
            _ => None,
        });
    reads.collect()
}

fn is_write(effect: &Effect) -> bool {
    matches!(&effect.call, Call::Database { sql, .. } if !starts_with_select(sql))
}

fn found_nothing(effect: &Effect) -> bool {
    let rows = &effect.result["ok"]["rows"];
    rows.as_array().is_some_and(Vec::is_empty)
}

/// The unique keys that the empty reads bind in full: no row has them.
#[derive(Clone, Debug, Default)]
pub(super) struct Absent(BTreeSet<Key>);

impl Absent {
    /// Only a read whose condition is the key and nothing more, and that no
    /// `LIMIT 0`, `OFFSET`, `FETCH`, or `HAVING` cut, shows that no row has
    /// the key.
    pub fn of(schema: &Schema, reads: &[(String, Vec<Value>)]) -> Absent {
        let shows = |sql: &str, params: &[Value]| {
            let words = words(sql);
            let only_terms = filter(sql).is_some_and(|filter| filter.only_terms);
            only_terms && !cuts_rows(&words, params)
        };
        let keys = reads.iter().filter(|(sql, params)| shows(sql, params));
        let keys = keys.filter_map(|(sql, params)| bound_key(schema, sql, params));
        Absent(keys.collect())
    }

    /// True when a read binds a full unique key of `table` that no row has.
    pub fn holds(&self, schema: &Schema, table: &Table, sql: &str, params: &[Value]) -> bool {
        let key = bound_key(schema, sql, params);
        key.is_some_and(|key| key.0 == table.name && self.0.contains(&key))
    }
}

/// True when a clause can leave out a row that the condition finds.
fn cuts_rows(words: &[String], params: &[Value]) -> bool {
    let value = |at: usize| clause_value(words, params, at);
    let mut indexed = words.iter().enumerate();
    indexed.any(|(at, word)| match word.as_str() {
        "limit" => value(at).is_none_or(|limit| limit == 0),
        "offset" => value(at) != Some(0),
        "fetch" | "having" => true,
        _ => false,
    })
}

/// The first unique key of the table of a one-table `SELECT` that its terms
/// bind in full, with the parameter values.
fn bound_key(schema: &Schema, sql: &str, params: &[Value]) -> Option<Key> {
    let filter = filter(sql)?;
    let table = table_of(schema, &filter)?;
    let mut bound: BTreeMap<&str, String> = BTreeMap::new();
    for &(index, column) in &filter.terms {
        if let (Some(name), Some(value)) = (column_name(table, column), params.get(index)) {
            bound.insert(name, key_text(value)?);
        }
    }
    unique_keys(table).into_iter().find_map(|key| {
        let values: Option<Vec<String>> =
            key.iter().map(|c| bound.get(c.as_str()).cloned()).collect();
        let values = values.filter(|_| !key.is_empty())?;
        Some((table.name.clone(), key.to_vec(), values))
    })
}

/// Where a live call ran, for a reason that people read: a long prefix can
/// hold many requests, and the one that stopped replay can be unrelated to
/// the target.
pub(super) fn places(capture: &Capture) -> BTreeMap<String, String> {
    let mut places = BTreeMap::new();
    let name = |op: &reproit_record::Operation| format!("{} ({})", op.id, op.name);
    places.insert(capture.startup.id.to_string(), "the startup".to_owned());
    for op in &capture.prefix {
        let text = format!("the prefix operation {}, before the target", name(op));
        places.insert(op.id.to_string(), text);
    }
    let target = format!("the target {}", name(&capture.target));
    places.insert(capture.target.id.to_string(), target);
    for op in &capture.children {
        places.insert(
            op.id.to_string(),
            format!("the child operation {}", name(op)),
        );
    }
    places
}
