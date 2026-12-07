//! Decision 96: why the live calls of a seeded replay can depend on state that
//! the capture never read.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::{
    Plan, Schema, Table, addresses, items, key_text, keys, ok_of, origin_tables, reach,
    result_rows, sql_of, unique_keys, words,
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
        let found = || {
            database.find_map(|c| {
                let nth = places.next(c);
                let same = self.results.same_as_recorded(c, nth);
                (!same).then(|| self.call_incomplete(schema, c)).flatten()
            })
        };
        self.incomplete.clone().map(Divergence::text).or_else(found)
    }

    fn call_incomplete(&self, schema: &Schema, seeded: &SeededCall) -> Option<Divergence> {
        let (sql, params) = sql_of(&seeded.call, self.system)?;
        let (sql, words) = (&*sql, words(&sql));
        if !words.first().is_some_and(|w| READS.contains(&w.as_str())) {
            return None;
        }
        // A lock or statement timeout ended the read before it read a row,
        // as the held lock of a pending call does (decision 240).
        if matches!(
            seeded.result["error"]["code"].as_str(),
            Some("55P03" | "57014")
        ) {
            return None;
        }
        if reach::matches_no_row(schema, sql, params, self.system) {
            return None;
        }
        // A long prefix holds requests that have nothing to do with the
        // target, so the reason names the one where the call ran.
        let place = self.places.get(seeded.operation_id.as_str());
        let place = place.map_or_else(|| seeded.operation_id.to_string(), String::clone);
        let summary = format!("{}, in {place}", seeded.call.summary());
        let texts: BTreeSet<String> = params.iter().filter_map(key_text).collect();
        let is_param = |value: &Value| key_text(value).is_some_and(|p| texts.contains(&p));
        let result = ok_of(&seeded.call, &seeded.result);
        let origins = items(&result["origins"]);
        let computed = origins.iter().any(|o| o["table"].is_null());
        let partly_read = |t: &&String| names_table(&words, t) && !self.full.contains(*t);
        for table in schema.tables.keys().filter(partly_read) {
            let definition = &schema.tables[table];
            if self.absent.holds(schema, definition, sql, params) {
                continue;
            }
            if computed {
                return Some(Divergence::text(format!(
                    "{summary}: a computed column over {table}, whose rows the capture read only in part"
                )));
            }
            let rows = self.seeded.get(table).map(BTreeMap::values);
            let made = self.created.get(table);
            let mut rows = rows.into_iter().flatten().chain(made.into_iter().flatten());
            if rows.any(|row| addresses(definition, row, &is_param)) {
                continue;
            }
            // A recorded read takes no answer, so the way forward is a query
            // that seeded replay can prove.
            let key = seeded.call.key();
            if self.reads.contains(&key) {
                let reason = recorded_read(&summary, definition, self.unplaced.contains_key(&key));
                return Some(Divergence::text(reason));
            }
            let reason = format!(
                "{summary}: it can read rows of {table} that the capture never read \
                 (no parameter is the key of a seeded row)"
            );
            let (operation, call) = (&seeded.operation_id, &seeded.call);
            let table = Some(definition.clone());
            return Some(Divergence::at(reason, operation, call, table));
        }
        self.default_value(schema, seeded, &summary)
    }

    /// A result value from a seeded row that the capture never read holds a
    /// default or a typed zero. A row that does not return its key is found
    /// by the key that its query binds.
    fn default_value(
        &self,
        schema: &Schema,
        seeded: &SeededCall,
        summary: &str,
    ) -> Option<Divergence> {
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

impl Schema {
    /// The script that locks each table of `sql`, a Postgres call that was
    /// pending at the crash, so it waits in seeded replay as it did in
    /// production (decision 240). A write lock lets reads of the table pass.
    pub fn pending_lock(&self, sql: &str) -> Option<String> {
        let words = words(sql);
        let tables = self.tables.keys().filter(|t| names_table(&words, t));
        let quoted: Vec<String> = tables
            .map(|t| format!("\"{}\"", t.replace('.', "\".\"")))
            .collect();
        let mode = match words.first().map(String::as_str).unwrap_or_default() {
            "select" | "with" => "ACCESS EXCLUSIVE",
            _ => "EXCLUSIVE",
        };
        (!quoted.is_empty())
            .then(|| format!("BEGIN;\nLOCK TABLE {} IN {mode} MODE;\n", quoted.join(", ")))
    }
}

fn names_table(words: &[String], table: &str) -> bool {
    let bare = table.rsplit('.').next().unwrap_or(table);
    let public = format!("public.{table}");
    let named = |w: &String| w == table || w == &public || (bare == table && w == bare);
    words.iter().any(named)
}
