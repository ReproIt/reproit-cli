//! Decision 96: why the live calls of a seeded replay can depend on state that
//! the capture never read.

use serde_json::{Map, Value, json};

use super::answer;
use super::keys::{KeyIndex, UniqueKey};
use super::{
    Plan, Schema, Table, Unread, items, key_text, keys, made_rows, ok_of, origin_tables, reach,
    result_rows, seed_value, sql_of, unique_keys, words,
};
use crate::serve::{Divergence, SeededCall};

const READS: &[&str] = &["select", "update", "delete", "with"];

impl Plan {
    /// The first reason the live calls can depend on unread state, if any.
    /// A read that can address unread rows names its call and table, so
    /// `--answer` can give rows of it. A recorded read that gives its recorded
    /// result at its place depends on no unread row (decision 186).
    pub fn incomplete(&self, schema: &Schema, calls: &[SeededCall]) -> Option<Divergence> {
        let mut places = reach::Places::default();
        let mut database = (calls.iter()).filter(|c| sql_of(&c.call, self.system).is_some());
        // The rows that the live inserts made so far (decision 304).
        let mut made = KeyIndex::default();
        let call = |c: &SeededCall| {
            if self.results.was_too_long(c) {
                let reason = "the capture recorded a value too long for its column here, and \
                              seeded replay widens such columns so that masks fit";
                return Some(Divergence::text(format!("{}: {reason}", c.call.summary())));
            }
            self.add_made(schema, c, &mut made);
            let nth = places.next(c);
            let same = self.results.same_as_recorded(c, nth, &self.stand_ins);
            let incomplete = || self.call_incomplete(schema, c, &made);
            (!same).then(incomplete).flatten()
        };
        let found = || database.find_map(call);
        self.incomplete.clone().map(Divergence::text).or_else(found)
    }

    /// Adds the rows that a live insert made, with the key that the
    /// database gave: a returned row, or the MySQL `last_insert_id`.
    fn add_made(&self, schema: &Schema, seeded: &SeededCall, made: &mut KeyIndex) {
        let Some((sql, params)) = sql_of(&seeded.call, self.system) else {
            return;
        };
        let result = ok_of(&seeded.call, &seeded.result);
        for (table, mut row) in made_rows(&sql, params, &result) {
            super::mysql::name_insert_id(schema, &table, &mut row);
            made.add(schema, &table, &row);
        }
    }

    fn call_incomplete(
        &self,
        schema: &Schema,
        seeded: &SeededCall,
        live: &KeyIndex,
    ) -> Option<Divergence> {
        let (sql, params) = sql_of(&seeded.call, self.system)?;
        let (sql, words) = (&*sql, words(&sql));
        if !words.first().is_some_and(|w| READS.contains(&w.as_str())) {
            return None;
        }
        // A lock or statement timeout ended the read before it read a row,
        // as the held lock of a pending call does (decisions 240 and 253). A MySQL
        // error number is `number` from `sqlx` and `errno` from `mysql2`.
        let error = &seeded.result["error"];
        let number = error["number"].as_u64().or_else(|| error["errno"].as_u64());
        let code = error["code"].as_str();
        let timed_out =
            matches!(code, Some("55P03" | "57014")) || matches!(number, Some(1205 | 3024));
        let no_row = || reach::matches_no_row(schema, sql, params, self.system);
        (!timed_out && !no_row()).then_some(())?;
        // A long prefix holds requests that have nothing to do with the
        // target, so the reason names the one where the call ran.
        let place = self.places.get(seeded.operation_id.as_str());
        let place = place.map_or_else(|| seeded.operation_id.to_string(), String::clone);
        let summary = format!("{}, in {place}", seeded.call.summary());
        let result = ok_of(&seeded.call, &seeded.result);
        let computed = answer::computed(&result);
        let key = seeded.call.key();
        let bound = reach::bound_keys(schema, sql, params);
        let partly_read = |t: &&String| names_table(&words, t) && !self.full.contains(*t);
        for table in schema.tables.keys().filter(partly_read) {
            let definition = &schema.tables[table];
            if self.absent.holds(schema, definition, sql, params) {
                continue;
            }
            if computed {
                return Some(computed_stop(seeded, &summary, table, &result));
            }
            // The seeded database checks an answer: the live result holds it.
            // An answer with no row holds when the read found only rows that
            // the replay made (decision 304).
            if let Some(answer) = self.answered.get(&key) {
                let answer: Vec<_> = answer.iter().filter(|(t, _)| t == table).collect();
                let made = |row: &Map<String, Value>| {
                    live.holds(schema, table, row) || self.made.holds(schema, table, row)
                };
                let mut found = result_rows(&result).filter(|(t, _)| t == table);
                let (holds, lacks) = if answer.is_empty() {
                    let why = format!("holds a row of {table} that the replay did not make");
                    (found.all(|(_, row)| made(&row)), why)
                } else {
                    let all = answer.iter().all(|(_, row)| holds_row(&result, table, row));
                    (all, "lacks a row of its answer".to_owned())
                };
                if holds {
                    continue;
                }
                return Some(Divergence::text(format!(
                    "{summary}: its result {lacks}, so the answer does not match the query. \
                     Answer with the rows that the read returns"
                )));
            }
            // A unique key in the filter reads at most one row (decision 293).
            let known = |k: &UniqueKey| {
                self.known.has(k, true) || self.made.has(k, false) || live.has(k, false)
            };
            if bound.iter().any(|k| k.0 == *table && known(k)) {
                continue;
            }
            // A recorded read takes no answer, so the way forward is a query
            // that seeded replay can prove.
            if self.reads.contains(&key) {
                let reason = recorded_read(&summary, definition, self.unplaced.contains_key(&key));
                return Some(Divergence::text(reason));
            }
            let reason = format!(
                "{summary}: it can read rows of {table} that the capture never read, because \
                 its filter binds no unique key of {table} to a row that the capture read or made"
            );
            let (operation, call) = (&seeded.operation_id, &seeded.call);
            let found = found_rows(definition, &result, &keys::bound(sql, params));
            let unread = Some((Unread::Rows(definition.clone()), found));
            return Some(Divergence::at(reason, operation, call, unread));
        }
        self.defaulted(schema, seeded, &summary)
    }

    /// A result value from a seeded row that the capture never read holds a
    /// default or a typed zero. A row that does not return its key is found
    /// by the key that its query binds.
    fn defaulted(&self, schema: &Schema, seeded: &SeededCall, summary: &str) -> Option<Divergence> {
        let (sql, params) = sql_of(&seeded.call, self.system)?;
        let result = ok_of(&seeded.call, &seeded.result);
        let one_table = origin_tables(items(&result["origins"])).len() == 1;
        let bound = keys::bound(&sql, params).into_iter().filter(|_| one_table);
        let bound: Map<String, Value> = bound.collect();
        result_rows(&result).find_map(|(table, columns)| {
            let columns = keys::with_bound(schema.tables.get(&table), columns, &bound);
            let key = self.known.primary(schema, &table, &columns)?;
            let seeded = self.seeded.get(&table)?.get(&key)?;
            let column = columns.keys().find(|c| !seeded.contains_key(*c))?;
            Some(Divergence::text(format!(
                "{summary}: {table}.{column} of a seeded row was never read, so it holds a default"
            )))
        })
    }
}

/// A computed column over rows that the capture read in part. A read stops at
/// its call and takes its result rows as an answer (decision 314).
fn computed_stop(seeded: &SeededCall, summary: &str, table: &str, result: &Value) -> Divergence {
    let reason = format!(
        "{summary}: a computed column over {table}, whose rows the capture read only in part"
    );
    if !answer::answerable_read(&seeded.call) {
        return Divergence::text(reason);
    }
    let unread = Some((Unread::Result(result.clone()), None));
    Divergence::at(reason, &seeded.operation_id, &seeded.call, unread)
}

/// Why seeded replay cannot prove a read that the capture holds, and what to change (decision 183).
fn recorded_read(summary: &str, table: &Table, unplaced: bool) -> String {
    let name = &table.name;
    let pk = table.primary_key.as_deref().unwrap_or_default().join(", ");
    let keys = unique_keys(table).into_iter().map(|key| key.join(", "));
    let keys = keys.collect::<Vec<_>>().join(" or ");
    let filter = format!(
        "Seeded replay proves a read only when it filters with column = $n (? in MySQL) by \
         a unique key of {name} ({keys}), or reads the whole table"
    );
    if unplaced {
        return format!(
            "{summary}: seeded replay could not seed the rows that this read returned in \
             the capture, because they hold no primary key of {name} ({pk}). Select {pk} \
             in this query, or filter by it. {filter}. Change the query and record the \
             failure again"
        );
    }
    format!(
        "{summary}: it can read rows of {name} that the capture never read, because no \
         parameter is a unique key of {name}. {filter}. Change the query and record the \
         failure again"
    )
}

/// True when a live result row of `table` agrees with the answered row on
/// every column that both hold, and they share a column.
fn holds_row(result: &Value, table: &str, answered: &Map<String, Value>) -> bool {
    let same = |a: &Value, b: &Value| match (key_text(a), key_text(b)) {
        (Some(a), Some(b)) => a == b,
        _ => seed_value(a) == seed_value(b),
    };
    let agrees = |(c, v): (&String, &Value)| answered.get(c).is_none_or(|a| same(a, v));
    let shares = |live: &Map<String, Value>| live.keys().any(|c| answered.contains_key(c));
    result_rows(result).any(|(t, live)| t == table && shares(&live) && live.iter().all(agrees))
}

/// The rows of `table` that a live read found in the seeded database, as an answer file
/// holds them, when each holds the primary key (decision 293). A read that found no row
/// gives no row, which says that no row matches, and an `example` row to copy: each column
/// that the read returns or filters by, with the value its filter binds or null (304).
fn found_rows(table: &Table, result: &Value, bound: &Map<String, Value>) -> Option<Value> {
    let stored = |c: &String| table.columns.iter().any(|d| d.name == *c && !d.generated);
    let pk = table.primary_key.as_deref().filter(|pk| !pk.is_empty())?;
    let mut rows = Vec::new();
    for (_, mut row) in result_rows(result).filter(|(t, _)| *t == table.name) {
        row.retain(|c, _| stored(c));
        let held = |c: &String| row.get(c).is_some_and(|v| !v.is_null());
        pk.iter().all(held).then_some(())?;
        rows.push(row);
    }
    if !rows.is_empty() {
        return Some(json!({"ok": {"rows": rows}}));
    }
    let origins = items(&result["origins"]).iter();
    let read = origins.filter(|o| o["table"] == table.name.as_str());
    let column = |o: &Value| Some(o["column"].as_str()?.to_owned());
    let mut names: Vec<String> = read.filter_map(column).collect();
    if names.is_empty() {
        names = table.columns.iter().map(|c| c.name.clone()).collect();
    }
    let filtered = table.columns.iter().map(|c| &c.name);
    let filtered = filtered.filter(|c| bound.keys().any(|b| b.eq_ignore_ascii_case(c)));
    names.extend(pk.iter().chain(filtered).cloned());
    let value = |c: &String| bound.iter().find(|(b, _)| b.eq_ignore_ascii_case(c));
    let pair = |c: String| (c.clone(), value(&c).map_or(Value::Null, |(_, v)| v.clone()));
    let example: Map<String, Value> = names.into_iter().filter(stored).map(pair).collect();
    Some(json!({"ok": {"rows": [], "example": example}}))
}

pub(super) fn names_table(words: &[String], table: &str) -> bool {
    let bare = table.rsplit('.').next().unwrap_or(table);
    let public = format!("public.{table}");
    let named = |w: &String| w == table || w == &public || (bare == table && w == bare);
    words.iter().any(named)
}
