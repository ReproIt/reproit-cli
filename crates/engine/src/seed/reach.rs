//! Reads that can reach no row the capture never read, although no seeded row
//! has their key (decision 186). Decision 96 alone failed on unrelated prefix
//! requests (trial 13). Such a read: gives its recorded result at its place,
//! binds a null parameter, binds a parameter the column type refuses, or binds
//! a full unique key that a recorded read found absent before any write.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Capture, Effect, Operation, OperationId, System};
use serde_json::Value;

use super::keys::UniqueKey;
use super::stand_in::StandIns;
use super::{Column, Schema, Table, clause_value, key_text, sql_of, unique_keys, verb, words};
use crate::redact::is_masked;
use crate::redact::sql::{Filter, filter};
use crate::serve::SeededCall;
use crate::turns::state_of;

/// The recorded result of each `SELECT`, by operation and call key, in the
/// order of its effects. An answered read is not a recording. Then each call
/// that failed with a value too long for its column (SQLSTATE 22001).
#[derive(Clone, Debug, Default)]
pub(super) struct Results(
    BTreeMap<(String, String), Vec<Value>>,
    BTreeSet<(String, String)>,
);

impl Results {
    pub fn of(capture: &Capture, system: System) -> Results {
        let mut results = Results::default();
        for operation in capture.operations() {
            let key = |e: &Effect| (operation.id.to_string(), e.call.key());
            let long = |e: &&Effect| too_long(&e.result()["error"]);
            let long_calls = operation.effects.iter().filter(long).map(key);
            results.1.extend(long_calls);
            let selects = operation.effects.iter();
            for effect in selects.filter(|e| is_select(e, system) == Some(true) && !e.is_answer()) {
                let list = results.0.entry(key(effect)).or_default();
                list.push(widthless(state_of(effect.result())));
            }
        }
        results
    }

    /// True when `live` is the `nth` call with its key in its operation, a
    /// `SELECT`, and gives the result that the recording holds there. A
    /// stand-in reads as its mask (decision 325).
    pub fn same_as_recorded(&self, live: &SeededCall, nth: usize, stand_ins: &StandIns) -> bool {
        let key = (live.operation_id.to_string(), live.call.key());
        let Some(recorded) = self.0.get(&key).and_then(|list| list.get(nth)) else {
            return false;
        };
        let mut live = widthless(state_of(&live.result));
        stand_ins.adopt(recorded, &mut live);
        *recorded == live
    }

    /// True when the call at the place of `live` failed in the capture with a
    /// value too long for its column. The seeded database widens columns, so
    /// it cannot give that error again (decision 296).
    pub fn was_too_long(&self, live: &SeededCall) -> bool {
        self.1
            .contains(&(live.operation_id.to_string(), live.call.key()))
    }
}

/// `pg` and `sqlx` give the SQLSTATE as `code`, and `mysql2` as `sqlState`.
fn too_long(error: &Value) -> bool {
    [&error["code"], &error["sqlState"]].contains(&&Value::from("22001"))
}

/// A MySQL column flag of an `ENUM` or a `SET`.
const ENUM_OR_SET: u64 = 256 | 2048;
/// The MySQL column type of a `VARCHAR`.
const VAR_STRING: u64 = 253;
/// The first OID that Postgres gives a type that a database made.
const FIRST_USER_OID: u64 = 16_384;
const TEXT_OID: u64 = 25;

/// A result with each column as the seeded database gives it, which widens
/// a column so that a mask fits: no MySQL width (decision 296), and an `ENUM`
/// or `SET` as a `VARCHAR`, and a Postgres type that the app made, such as
/// an enum, as `text` (decision 297). The OID of such a type is not the same
/// in two databases.
pub(super) fn widthless(mut result: Value) -> Value {
    let fields = result
        .pointer_mut("/ok/fields")
        .and_then(Value::as_array_mut);
    for field in fields
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        field.remove("max_length");
        field.remove("columnLength");
        let flags = field.get("flags").and_then(Value::as_u64).unwrap_or(0);
        if flags & ENUM_OR_SET != 0 {
            field.insert("flags".into(), (flags & !ENUM_OR_SET).into());
            for key in ["type", "columnType"] {
                if let Some(kind) = field.get_mut(key) {
                    *kind = VAR_STRING.into();
                }
            }
        }
        if field.get("dataTypeID").and_then(Value::as_u64) >= Some(FIRST_USER_OID) {
            field.insert("dataTypeID".into(), TEXT_OID.into());
        }
    }
    result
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

/// `Some(true)` for a Postgres `SELECT`, `Some(false)` for another statement.
fn is_select(effect: &Effect, system: System) -> Option<bool> {
    sql_of(&effect.call, system).map(|(sql, _)| verb(&sql) == "select")
}

/// True when a one-table `SELECT` can return no row and read no row: a term
/// that every row must meet has a null parameter, or one the column type
/// refuses.
pub(super) fn matches_no_row(schema: &Schema, sql: &str, params: &[Value], system: System) -> bool {
    let Some(filter) = filter(sql) else {
        return false;
    };
    let table = table_of(schema, &filter);
    filter.terms.iter().any(|&(index, name)| {
        let column = table.and_then(|table| column(table, name));
        // MySQL compares a refused value as a number, so only null stands there.
        let postgres = system == System::Postgres;
        let fails = |p: &Value| postgres && column.is_some_and(|c| refused(&c.type_name, p));
        params.get(index).is_some_and(|p| p.is_null() || fails(p))
    })
}

/// The table of a filter: `public.t` is `t`. A name with no exact match takes
/// the lowercase one, as Postgres folds a name that is not quoted.
fn table_of<'a>(schema: &'a Schema, filter: &Filter) -> Option<&'a Table> {
    let name = match filter.table.as_slice() {
        [table] | ["public", table] => (*table).to_owned(),
        [space, table] => format!("{space}.{table}"),
        _ => return None,
    };
    let (tables, lower) = (&schema.tables, name.to_ascii_lowercase());
    tables.get(&name).or_else(|| tables.get(&lower))
}

/// The column `name`, or its lowercase form.
fn column<'a>(table: &'a Table, name: &str) -> Option<&'a Column> {
    let lower = name.to_ascii_lowercase();
    let found = table.columns.iter().find(|c| c.name == name);
    found.or_else(|| table.columns.iter().find(|c| c.name == lower))
}

/// True when Postgres refuses `param` for a column of type `kind` before it
/// reads a row. Only sure cases count: an integer from text with no digit and
/// a UUID that does not have the UUID form. A text parameter (Node.js `pg`)
/// fails in the type's input function, and a typed one (Rust) has no `=`
/// operator with the column type. A number for an integer column can compare
/// as a `numeric`, and a mask stands for a value that the app had, so neither
/// counts.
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

/// True when `text` can be a UUID for Postgres: 32 hex digits, maybe with `-` and braces.
fn uuid_form(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_hexdigit() || matches!(c, '-' | '{' | '}');
    let digits = text.chars().filter(char::is_ascii_hexdigit).count();
    text.chars().all(allowed) && digits == 32
}

/// The recorded `SELECT`s that found no row and finished before any write of
/// the capture that can remove a row could start, as (SQL, parameters).
/// Before that write no operation can have removed a row, so an empty result
/// shows the seeded state. A plain insert removes none (decision 304). The
/// startup runs before the seed in both places, so it does not count. A
/// capture without times gives none.
pub(super) fn empty_reads(capture: &Capture, system: System) -> Vec<(String, Vec<Value>)> {
    let startup = OperationId::startup();
    let driven = || capture.operations().filter(|op| op.id != startup);
    let removes = |e: &Effect| {
        let words = sql_of(&e.call, system).map(|(sql, _)| words(&sql));
        let words = words.unwrap_or_default();
        let plain_insert =
            words.first().is_some_and(|w| w == "insert") && !words.iter().any(|w| w == "update");
        is_select(e, system) == Some(false) && !plain_insert
    };
    let writes = |op: &&Operation| op.effects.iter().any(removes);
    let start = |op: &Operation| op.span.map_or(0, |span| span.start_us);
    let first_write = driven().filter(writes).map(start).min();
    let before = |effect: &&Effect| {
        let at = effect.at_us;
        at.is_some_and(|at| first_write.is_none_or(|write| at < write))
    };
    let found_nothing =
        |e: &&Effect| (e.result()["ok"]["rows"].as_array()).is_some_and(Vec::is_empty);
    let effects = driven().flat_map(|op| &op.effects).filter(found_nothing);
    let empty = effects.filter(|e| is_select(e, system) == Some(true) && !e.is_answer());
    let reads = empty.filter(before).filter_map(|e| sql_of(&e.call, system));
    let owned = |(sql, params): (Cow<str>, &[Value])| (sql.into_owned(), params.to_vec());
    reads.map(owned).collect()
}

/// The unique keys that the empty reads bind in full: no row has them.
#[derive(Clone, Debug, Default)]
pub(super) struct Absent(BTreeSet<UniqueKey>);

impl Absent {
    /// Only a read whose condition is the key and nothing more, and that no
    /// `LIMIT 0`, `OFFSET`, `FETCH`, or `HAVING` cut, shows that no row has
    /// the key.
    pub fn of(schema: &Schema, reads: &[(String, Vec<Value>)]) -> Absent {
        let shows = |sql: &str, params: &[Value]| {
            let only_terms = filter(sql).is_some_and(|filter| filter.only_terms);
            only_terms && !cuts_rows(&words(sql), params)
        };
        let keys = reads.iter().filter(|(sql, params)| shows(sql, params));
        let keys = keys.flat_map(|(sql, params)| bound_keys(schema, sql, params));
        Absent(keys.collect())
    }

    /// True when a read binds a full unique key of `table` that no row has.
    pub fn holds(&self, schema: &Schema, table: &Table, sql: &str, params: &[Value]) -> bool {
        let mut keys = bound_keys(schema, sql, params).into_iter();
        keys.any(|key| key.0 == table.name && self.0.contains(&key))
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

/// The unique keys of the seeded schema that the terms of a one-table
/// `SELECT`, `UPDATE`, or `DELETE` bind in full, with the parameter values.
/// Such a statement reads at most one row for each key (decision 293).
pub(super) fn bound_keys(schema: &Schema, sql: &str, params: &[Value]) -> Vec<UniqueKey> {
    let Some((table, filter)) = filter(sql).and_then(|f| Some((table_of(schema, &f)?, f))) else {
        return Vec::new();
    };
    let mut bound: BTreeMap<&str, String> = BTreeMap::new();
    for &(index, name) in &filter.terms {
        let value = params.get(index).and_then(key_text);
        if let (Some(column), Some(value)) = (column(table, name), value) {
            bound.insert(&column.name, value);
        }
    }
    let value = |c: &String| bound.get(c.as_str()).cloned();
    let values = |key: &[String]| key.iter().map(value).collect::<Option<Vec<_>>>();
    let keys = unique_keys(table).into_iter().filter(|key| !key.is_empty());
    let bound_key = |key: &[String]| Some((table.name.clone(), key.to_vec(), values(key)?));
    keys.filter_map(bound_key).collect()
}

/// Where a live call ran, for a reason that people read: a long prefix can
/// hold many requests, and the one that stopped replay can be unrelated to
/// the target.
pub(super) fn places(capture: &Capture) -> BTreeMap<String, String> {
    let name = |op: &Operation| format!("{} ({})", op.id, op.name);
    let before = |op| format!("the prefix operation {}, before the target", name(op));
    let prefix = capture.prefix.iter().map(|op| (op, before(op)));
    let target = format!("the target {}", name(&capture.target));
    let children = capture.children.iter();
    let children = children.map(|op| (op, format!("the child operation {}", name(op))));
    let startup = [(&capture.startup, "the startup".to_owned())].into_iter();
    let head = startup.chain(prefix).chain([(&capture.target, target)]);
    let all = head.chain(children);
    all.map(|(op, text)| (op.id.to_string(), text)).collect()
}
