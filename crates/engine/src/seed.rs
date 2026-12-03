//! Seeded replay: the state a capture read, and what it cannot know.
//!
//! `Recorded::of` collects from a capture the rows that read statements
//! returned (by the table and column each value came from, decision 93), the
//! tables that some query read in full, and the cache keys whose first
//! command was a read. `Recorded::plan` turns them, with the schema of the
//! seeded database, into the SQL and the Redis commands that write them
//! (decision 95). `Plan::incomplete` applies the rules of decision 96 to the
//! live calls of one seeded replay. The CLI runs the servers: nothing here
//! does I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use reproit_record::limits::SEEDED_ROWS;
use reproit_record::{Call, Capture, Operation};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::serve::{Divergence, SeededCall, Unrecorded};

/// The tables of the seeded database as one JSON array. The CLI runs it with
/// `psql` after the app's startup has created the schema.
pub const SCHEMA_QUERY: &str = "SELECT coalesce(json_agg(json_build_object( \
 'name', CASE WHEN n.nspname = 'public' THEN c.relname ELSE n.nspname || '.' || c.relname END, \
 'columns', (SELECT json_agg(json_build_object('name', a.attname, \
   'type', format_type(a.atttypid, a.atttypmod), 'not_null', a.attnotnull, \
   'has_default', a.atthasdef OR a.attidentity <> '', 'generated', a.attgenerated <> '', \
   'enum_first', (SELECT e.enumlabel FROM pg_enum e WHERE e.enumtypid = a.atttypid \
     ORDER BY e.enumsortorder LIMIT 1)) ORDER BY a.attnum) \
   FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), \
 'primary_key', (SELECT json_agg(a.attname ORDER BY array_position(i.indkey::int2[], a.attnum)) \
   FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
   WHERE i.indrelid = c.oid AND i.indisprimary), \
 'unique_keys', (SELECT json_agg((SELECT json_agg(a.attname ORDER BY array_position(i.indkey::int2[], a.attnum)) \
   FROM pg_attribute a WHERE a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey))) \
   FROM pg_index i WHERE i.indrelid = c.oid AND i.indisunique AND i.indexprs IS NULL AND i.indpred IS NULL), \
 'sequences', (SELECT json_agg(json_build_object('column', a.attname, 'sequence', s.seq)) \
   FROM pg_attribute a, LATERAL (SELECT pg_get_serial_sequence( \
     quote_ident(n.nspname) || '.' || quote_ident(c.relname), a.attname) AS seq) s \
   WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND s.seq IS NOT NULL))), \
 '[]') FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
 WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
 AND n.nspname NOT LIKE 'pg_toast%'";

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    pub primary_key: Option<Vec<String>>,
    /// Every unique key with plain columns, the primary key too.
    pub unique_keys: Option<Vec<Vec<String>>>,
    pub sequences: Option<Vec<Sequence>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub not_null: bool,
    pub has_default: bool,
    pub generated: bool,
    pub enum_first: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Sequence {
    pub column: String,
    pub sequence: String,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    tables: BTreeMap<String, Table>,
}

impl Schema {
    /// The output of `SCHEMA_QUERY`.
    pub fn parse(text: &str) -> Result<Schema, String> {
        let tables: Vec<Table> = serde_json::from_str(text.trim())
            .map_err(|error| format!("the seeded database schema is not valid: {error}"))?;
        let tables = tables.into_iter().map(|t| (t.name.clone(), t)).collect();
        Ok(Schema { tables })
    }

    /// The primary key of a row of `table`, or `None` when the table has no
    /// primary key or the row lacks a key column.
    fn row_key(&self, table: &str, row: &Map<String, Value>) -> Option<Vec<String>> {
        let columns = self.tables.get(table)?.primary_key.as_deref()?;
        let key: Option<Vec<String>> = columns.iter().map(|c| key_text(row.get(c)?)).collect();
        key.filter(|key| !key.is_empty())
    }
}

/// The state a capture read, in recorded order.
#[derive(Clone, Debug, Default)]
pub struct Recorded {
    /// The columns of one table row from one result row.
    rows: Vec<(String, Map<String, Value>)>,
    /// Tables that a query read with no filter.
    full: BTreeSet<String>,
    /// One `redis-cli` line for each cache key whose first command was a read.
    writes: Vec<String>,
    /// Every cache key a command used so far.
    touched: BTreeSet<String>,
    /// The rows an `INSERT ... RETURNING` of the capture made. Replay makes
    /// them again, so they are not seeded.
    created: Vec<(String, Map<String, Value>)>,
    /// Rows that a developer wrote with `port --answer` for a read that the
    /// capture never made (decision 178). They never hide a recorded row.
    answered: Vec<(String, Map<String, Value>)>,
    /// The recorded Postgres major version.
    pub major: Option<u64>,
}

/// What seeded replay writes, and what it knows for `incomplete`.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// One transaction for `psql`.
    pub sql: String,
    /// One `redis-cli` command per line.
    pub redis: String,
    /// Why the seeded state cannot be written in full.
    pub incomplete: Option<String>,
    /// A table the capture read that the seeded schema lacks.
    pub missing: Option<String>,
    full: BTreeSet<String>,
    /// For each table, each seeded row by its primary key.
    seeded: BTreeMap<String, BTreeMap<Vec<String>, Map<String, Value>>>,
    /// For each table, the rows that the replayed inserts make.
    created: BTreeMap<String, Vec<Map<String, Value>>>,
}

/// Words that make a query read only part of a table. `where`, `limit`, and
/// `offset` are judged apart (`is_filtered`).
const FILTERS: &[&str] = &["fetch", "having", "join", "union", "intersect", "except"];
const READS: &[&str] = &["select", "update", "delete", "with"];
const CACHE_READS: &[&str] = &["GET", "MGET", "HGET", "HGETALL"];

impl Recorded {
    pub fn of(capture: &Capture) -> Recorded {
        let mut operations: Vec<&Operation> = capture.operations().collect();
        operations.sort_by_key(|operation| operation.span.map(|span| span.start_us));
        let mut recorded = Recorded::default();
        for effect in operations.iter().flat_map(|operation| &operation.effects) {
            match (&effect.call, effect.result.get("ok")) {
                (Call::Database { .. }, Some(ok)) if effect.answered => {
                    let rows = items(&ok["rows"]).iter();
                    let origins = items(&ok["origins"]);
                    let rows = rows.flat_map(|row| row_columns(origins, row));
                    recorded.answered.extend(rows);
                }
                (Call::Database { sql, params }, Some(ok)) => recorded.database(sql, params, ok),
                (Call::Cache { command, args }, Some(ok)) => recorded.cache(command, args, ok),
                _ => {}
            }
        }
        recorded
    }

    fn database(&mut self, sql: &str, params: &[Value], result: &Value) {
        let major = result["server_version_num"].as_u64().map(|v| v / 10_000);
        self.major = self.major.or(major);
        let (origins, rows) = (items(&result["origins"]), items(&result["rows"]));
        let words = words(sql);
        // An upsert can return a row that was there before.
        let upsert = words.iter().any(|word| word == "update");
        if words.first().map(String::as_str) == Some("insert") && !upsert {
            let mut made: Vec<_> = rows.iter().flat_map(|r| row_columns(origins, r)).collect();
            // A one-row insert also gives the columns of its parameters, so
            // a later read by one of them (an email) finds the row.
            if let [(_, columns)] = made.as_mut_slice() {
                for (index, column) in crate::redact::sql::param_names(sql) {
                    if let Some(value) = params.get(index) {
                        columns
                            .entry(column.to_owned())
                            .or_insert_with(|| seed_value(value));
                    }
                }
            }
            self.created.extend(made);
        }
        if words.first().map(String::as_str) != Some("select") || origins.is_empty() {
            return;
        }
        let tables: BTreeSet<&str> = origins.iter().filter_map(|o| o["table"].as_str()).collect();
        if tables.len() == 1 && !is_filtered(&words, params, rows.len()) {
            self.full.extend(tables.iter().map(|t| (*t).to_owned()));
        }
        self.rows
            .extend(rows.iter().flat_map(|row| row_columns(origins, row)));
    }

    fn cache(&mut self, command: &str, args: &[Value], reply: &Value) {
        let command = command.to_ascii_uppercase();
        let texts: Vec<String> = args.iter().map(text_of).collect();
        let keys = if command == "MGET" { texts.len() } else { 1 };
        let reply_text = |reply: &Value| (!reply.is_null()).then(|| text_of(reply));
        // The Redis write of what the read returned for key `index`.
        let write = |index: usize| -> Option<(&str, Vec<String>)> {
            Some(match command.as_str() {
                "MGET" => ("SET", vec![reply_text(&reply[index])?]),
                "HGET" => ("HSET", vec![texts.get(1)?.clone(), reply_text(reply)?]),
                "HGETALL" => {
                    let fields = reply.as_object().filter(|m| !m.is_empty())?;
                    let pairs = fields.iter().flat_map(|(f, v)| [f.clone(), text_of(v)]);
                    ("HSET", pairs.collect())
                }
                _ => ("SET", vec![reply_text(reply)?]),
            })
        };
        for (index, key) in texts.iter().take(keys).enumerate() {
            // A key that a recorded write made first is made again by replay.
            if !self.touched.insert(key.clone()) || !CACHE_READS.contains(&command.as_str()) {
                continue;
            }
            if let Some((verb, values)) = write(index) {
                let words = [verb.to_owned(), key.clone()].into_iter().chain(values);
                let quoted: Vec<String> = words.map(|word| redis_quote(&word)).collect();
                self.writes.push(quoted.join(" ") + "\n");
            }
        }
    }

    /// The SQL and Redis commands that write the recorded state into a
    /// database with `schema`.
    pub fn plan(&self, schema: &Schema) -> Plan {
        let mut plan = Plan {
            full: self.full.clone(),
            ..Plan::default()
        };
        for (table, columns) in &self.created {
            let rows = plan.created.entry(table.clone()).or_default();
            rows.push(columns.clone());
        }
        let made = self.created.iter();
        let made: BTreeSet<(&String, Vec<String>)> = made
            .filter_map(|(t, c)| Some((t, schema.row_key(t, c)?)))
            .collect();
        for (table, columns) in &self.rows {
            if !schema.tables.contains_key(table) {
                plan.missing.get_or_insert_with(|| table.clone());
            }
            let Some(key) = schema.row_key(table, columns) else {
                continue;
            };
            if made.contains(&(table, key.clone())) {
                continue;
            }
            let row = plan.seeded.entry(table.clone()).or_default();
            let row = row.entry(key).or_default();
            for (column, value) in columns {
                row.entry(column.clone()).or_insert_with(|| value.clone());
            }
        }
        self.seed_answered(schema, &mut plan);
        let count = self.writes.len() + plan.seeded.values().map(BTreeMap::len).sum::<usize>();
        if count > SEEDED_ROWS {
            plan.incomplete = Some(format!(
                "the capture read {count} rows and cache keys, above the seeded limit of {SEEDED_ROWS}"
            ));
            return plan;
        }
        plan.sql = String::from("BEGIN;\nSET LOCAL session_replication_role = replica;\n");
        for (table, rows) in &plan.seeded {
            let (definition, target) = (&schema.tables[table], table_ident(table));
            for columns in rows.values() {
                match insert(definition, columns) {
                    Ok(statement) => plan.sql.push_str(&statement),
                    Err(reason) => plan.incomplete = Some(reason),
                }
            }
            for sequence in definition.sequences.as_deref().unwrap_or_default() {
                let (name, column) = (literal(&sequence.sequence), ident(&sequence.column));
                let _ = writeln!(
                    plan.sql,
                    "SELECT setval({name}, max({column})) FROM {target} HAVING max({column}) IS NOT NULL;"
                );
            }
        }
        // Replay makes the rows the capture inserted, so each sequence gives
        // the first recorded value next.
        for (table, definition) in &schema.tables {
            for sequence in definition.sequences.as_deref().unwrap_or_default() {
                let values = self.created.iter().filter(|(t, _)| t == table);
                // Node.js gives a bigint as a string.
                let number = |v: &Value| v.as_i64().or_else(|| v.as_str()?.parse().ok());
                let values = values.filter_map(|(_, c)| number(c.get(&sequence.column)?));
                if let Some(first) = values.min().filter(|first| *first > 0) {
                    let name = literal(&sequence.sequence);
                    let _ = writeln!(plan.sql, "SELECT setval({name}, {first}, false);");
                }
            }
        }
        plan.sql.push_str("COMMIT;\n");
        plan.redis = self.writes.concat();
        plan
    }

    /// Adds the answered rows to the plan. A row with the key of a row that
    /// the capture read or made would hide it, so the plan is incomplete.
    fn seed_answered(&self, schema: &Schema, plan: &mut Plan) {
        for (table, columns) in &self.answered {
            let Some(definition) = schema.tables.get(table) else {
                plan.missing.get_or_insert_with(|| table.clone());
                continue;
            };
            let mut known = self.rows.iter().chain(&self.created);
            let hides = known.any(|(t, row)| t == table && same_key(definition, row, columns));
            let key = schema.row_key(table, columns).filter(|_| !hides);
            let rows = plan.seeded.entry(table.clone()).or_default();
            match key {
                Some(key) if !rows.contains_key(&key) => {
                    rows.insert(key, columns.clone());
                }
                _ => {
                    plan.incomplete = Some(format!(
                        "an answered row of {table} has no primary key, or the key of another \
                         row. An answer never hides a recorded row"
                    ));
                }
            }
        }
    }
}

/// True when a read can take rows as an answer: a `SELECT`, or a `WITH`
/// query. Seeded replay runs a write against the seeded rows.
pub fn answerable_read(call: &Call) -> bool {
    let Call::Database { sql, .. } = call else {
        return false;
    };
    words(sql)
        .first()
        .is_some_and(|w| w == "select" || w == "with")
}

/// Checks the rows that a developer wrote for a read that seeded replay
/// stopped at, and gives the result to store. The rows get their origins,
/// so `Recorded::of` seeds them like rows that a read returned. Each row
/// must hold the primary key, no row may have the key of a row that the
/// capture read or made, and some row must have the key the query asks for.
pub fn answer_rows(
    capture: &Capture,
    table: &Table,
    call: &Call,
    result: &Value,
) -> Result<Value, String> {
    let (Call::Database { params, .. }, true) = (call, answerable_read(call)) else {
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
    let known = recorded
        .rows
        .iter()
        .chain(&recorded.created)
        .chain(&recorded.answered);
    let known: Vec<&Map<String, Value>> =
        known.filter(|(t, _)| t == name).map(|(_, r)| r).collect();
    let params: BTreeSet<String> = params.iter().filter_map(key_text).collect();
    let is_param = |value: &Value| key_text(value).is_some_and(|v| params.contains(&v));
    let mut addressed = false;
    for (index, row) in rows.iter().enumerate() {
        let row = row
            .as_object()
            .ok_or_else(|| format!("row {index} is not an object"))?;
        let list = || columns.iter().copied().collect::<Vec<_>>().join(", ");
        if let Some(column) = row.keys().find(|c| !columns.contains(c.as_str())) {
            return Err(format!(
                "row {index}: {name} has no column {column} (it has {})",
                list()
            ));
        }
        if let Some(column) = pk.iter().find(|c| row.get(*c).is_none_or(Value::is_null)) {
            return Err(format!(
                "row {index} has no value for the primary key column {column}"
            ));
        }
        let earlier = rows[..index].iter().filter_map(Value::as_object);
        if known
            .iter()
            .copied()
            .chain(earlier)
            .any(|other| same_key(table, other, row))
        {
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
    let names = rows
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|row| row.keys());
    let names: BTreeSet<&String> = names.collect();
    let origin = |c: &String| json!({"name": c, "table": name, "column": c});
    let origins: Vec<Value> = names.into_iter().map(origin).collect();
    Ok(json!({"ok": {"rows": rows, "origins": origins}}))
}

/// The unique keys of a table, or its primary key when it lists none.
fn unique_keys(table: &Table) -> Vec<&[String]> {
    match &table.unique_keys {
        Some(keys) if !keys.is_empty() => keys.iter().map(Vec::as_slice).collect(),
        _ => table.primary_key.as_deref().into_iter().collect(),
    }
}

/// True when two rows have the same value for every column of a unique key.
fn same_key(table: &Table, a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    let equal = |c: &String| {
        let (a, b) = (a.get(c).and_then(key_text), b.get(c).and_then(key_text));
        a.is_some() && a == b
    };
    unique_keys(table)
        .into_iter()
        .any(|key| !key.is_empty() && key.iter().all(equal))
}

/// True when every column of some unique key of `row` holds a value that
/// `is_param` accepts: the query can find the row by its parameters.
fn addresses(table: &Table, row: &Map<String, Value>, is_param: &dyn Fn(&Value) -> bool) -> bool {
    let all =
        |key: &[String]| !key.is_empty() && key.iter().all(|c| row.get(c).is_some_and(is_param));
    unique_keys(table).into_iter().any(all)
}

impl Plan {
    /// Why the live calls of a seeded replay can depend on state the capture
    /// never read (decision 96), if they can.
    /// A read that can address rows the capture never read names its call
    /// and table, so `port --answer` can give rows of it.
    pub fn incomplete(&self, schema: &Schema, calls: &[SeededCall]) -> Option<Divergence> {
        let found = || calls.iter().find_map(|c| self.call_incomplete(schema, c));
        self.incomplete.clone().map(Divergence::text).or_else(found)
    }

    fn call_incomplete(&self, schema: &Schema, seeded: &SeededCall) -> Option<Divergence> {
        let Call::Database { sql, params } = &seeded.call else {
            return None;
        };
        let words = words(sql);
        if !words.first().is_some_and(|w| READS.contains(&w.as_str())) {
            return None;
        }
        let summary = seeded.call.summary();
        let params: BTreeSet<String> = params.iter().filter_map(key_text).collect();
        let is_param = |value: &Value| key_text(value).is_some_and(|p| params.contains(&p));
        let result = seeded.result.get("ok").unwrap_or(&Value::Null);
        let origins = items(&result["origins"]);
        let computed = origins.iter().any(|o| o["table"].is_null());
        let partly_read = |t: &&String| names_table(&words, t) && !self.full.contains(*t);
        for table in schema.tables.keys().filter(partly_read) {
            if computed {
                return Some(Divergence::text(format!(
                    "{summary}: a computed column over {table}, whose rows the capture read only in part"
                )));
            }
            let definition = &schema.tables[table];
            let rows = self.seeded.get(table).map(BTreeMap::values);
            let made = self.created.get(table);
            let mut rows = rows.into_iter().flatten().chain(made.into_iter().flatten());
            if !rows.any(|row| addresses(definition, row, &is_param)) {
                let reason = format!(
                    "{summary}: it can read rows of {table} that the capture never read \
                     (no parameter is the key of a seeded row)"
                );
                let unrecorded = Some(Unrecorded {
                    operation: seeded.operation_id.clone(),
                    call: seeded.call.clone(),
                    table: Some(definition.clone()),
                });
                return Some(Divergence { reason, unrecorded });
            }
        }
        // A result value from a seeded row that the capture never read holds
        // a default or a typed zero.
        let rows = items(&result["rows"]).iter();
        let mut by_table = rows.flat_map(|row| row_columns(origins, row));
        by_table.find_map(|(table, columns)| {
            let key = schema.row_key(&table, &columns)?;
            let seeded = self.seeded.get(&table)?.get(&key)?;
            let column = columns.keys().find(|c| !seeded.contains_key(*c))?;
            Some(Divergence::text(format!(
                "{summary}: {table}.{column} of a seeded row was never read, so it holds a default"
            )))
        })
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The values of one result row by the table and column each came from, in
/// the form Postgres reads.
fn row_columns(origins: &[Value], row: &Value) -> BTreeMap<String, Map<String, Value>> {
    let names = origins.iter().map(|o| o["name"].as_str().unwrap_or(""));
    let names: Vec<&str> = names.collect();
    let mut by_table: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (index, origin) in origins.iter().enumerate() {
        let (Some(table), Some(column)) = (origin["table"].as_str(), origin["column"].as_str())
        else {
            continue;
        };
        // An object row keeps one value per name, so a name that two columns
        // share has no reliable value.
        let value = match row {
            Value::Array(items) => items.get(index),
            _ if names.iter().filter(|n| **n == names[index]).count() > 1 => None,
            _ => row.get(names[index]),
        };
        if let Some(value) = value {
            let columns = by_table.entry(table.to_owned()).or_default();
            columns.insert(column.to_owned(), seed_value(value));
        }
    }
    by_table
}

/// The `INSERT` of one seeded row: recorded columns, then a typed zero for
/// each `NOT NULL` column with no default that no read returned.
fn insert(table: &Table, recorded: &Map<String, Value>) -> Result<String, String> {
    let mut values = Map::new();
    for column in table.columns.iter().filter(|c| !c.generated) {
        let value = match recorded.get(&column.name) {
            Some(value) => value.clone(),
            None if column.not_null && !column.has_default => zero(column).ok_or_else(|| {
                format!(
                    "column {}.{} of type {} was never read and has no default or zero value",
                    table.name, column.name, column.type_name
                )
            })?,
            None => continue,
        };
        values.insert(column.name.clone(), value);
    }
    let names: Vec<String> = values.keys().map(|n| ident(n)).collect();
    let key = table.primary_key.as_deref().unwrap_or_default();
    // A typed zero only fills a new row: it never replaces a value the
    // startup wrote.
    let updates: Vec<String> = (values.keys())
        .filter(|name| !key.contains(name) && recorded.contains_key(*name))
        .map(|name| format!("{0} = EXCLUDED.{0}", ident(name)))
        .collect();
    let conflict = match updates.join(", ") {
        set if set.is_empty() => "DO NOTHING".to_owned(),
        set => format!("DO UPDATE SET {set}"),
    };
    let keys: Vec<String> = key.iter().map(|k| ident(k)).collect();
    let (target, list, keys) = (table_ident(&table.name), names.join(", "), keys.join(", "));
    let json = literal(&Value::Object(values).to_string());
    Ok(format!(
        "INSERT INTO {target} ({list}) OVERRIDING SYSTEM VALUE SELECT {list} FROM \
         jsonb_populate_record(NULL::{target}, {json}::jsonb) ON CONFLICT ({keys}) {conflict};\n"
    ))
}

/// The typed zero of a column type, or `None` for a type with no obvious one.
fn zero(column: &Column) -> Option<Value> {
    let kind = column.type_name.as_str();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    let numbers = [
        "smallint", "integer", "bigint", "numeric", "real", "double", "money",
    ];
    Some(match kind {
        _ if column.enum_first.is_some() => json!(column.enum_first),
        _ if kind.ends_with("[]") => json!([]),
        _ if starts(&numbers) => json!(0),
        _ if starts(&["text", "character", "citext", "name"]) => json!(""),
        "boolean" => json!(false),
        "date" => json!("1970-01-01"),
        _ if starts(&["timestamp"]) => json!("1970-01-01 00:00:00+00"),
        _ if starts(&["time"]) => json!("00:00:00"),
        "interval" => json!("0"),
        "uuid" => json!("00000000-0000-0000-0000-000000000000"),
        "json" | "jsonb" => json!({}),
        "bytea" => json!("\\x"),
        _ => return None,
    })
}

/// A recorded value in the form Postgres reads from JSON. The Node.js SDK
/// tags dates, bytes, and big integers (decision 82).
fn seed_value(value: &Value) -> Value {
    if let Some(ms) = value.get("$date_ms").and_then(Value::as_i64) {
        return json!(iso_from_ms(ms));
    }
    let tagged = |tag: &str| value.get(tag).and_then(Value::as_str);
    if let Some(text) = tagged("$date").or_else(|| tagged("$bigint")) {
        return json!(text);
    }
    if let Some(data) = tagged("$bytes") {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data);
        return json!(format!("\\x{}", hex::encode(bytes.unwrap_or_default())));
    }
    value.clone()
}

/// The text of a scalar that can be a key: parameters and key columns compare
/// in this form, so `1`, `"1"`, and a tagged big integer are the same key.
fn key_text(value: &Value) -> Option<String> {
    match seed_value(value) {
        Value::String(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Object(map) => map.get("uuid").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

fn text_of(value: &Value) -> String {
    match seed_value(value) {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

/// The lowercase words of a SQL text, outside string literals. A quoted
/// identifier is one word, a placeholder keeps its `$`, and `1=1` reads as
/// `true`.
fn words(sql: &str) -> Vec<String> {
    let sql = sql.replace("1=1", " true ").replace("1 = 1", " true ");
    let mut words = Vec::new();
    let mut chars = sql.chars().peekable();
    let in_word = |c: &char| c.is_alphanumeric() || *c == '_' || *c == '.';
    while let Some(c) = chars.next() {
        if c == '\'' {
            while chars.next().is_some_and(|c| c != '\'') {}
        } else if c == '"' {
            let word: String = chars.by_ref().take_while(|c| *c != '"').collect();
            words.push(word.to_ascii_lowercase());
        } else if in_word(&c) || c == '$' {
            let mut word = c.to_string();
            while let Some(next) = chars.next_if(in_word) {
                word.push(next);
            }
            words.push(word.to_ascii_lowercase());
        }
    }
    words
}

/// True when a query can have left out rows of its table. ORMs add filters
/// that cut nothing (Prisma: `WHERE 1=1 ... OFFSET $1` with 0), so those do
/// not count, and neither does a `LIMIT` above the rows that came back.
fn is_filtered(words: &[String], params: &[Value], rows: usize) -> bool {
    let value = |at: usize| -> Option<usize> {
        let word = words.get(at + 1)?;
        match word.strip_prefix('$') {
            Some(index) => {
                let param = params.get(index.parse::<usize>().ok()?.checked_sub(1)?)?;
                key_text(param)?.parse().ok()
            }
            None => word.parse().ok(),
        }
    };
    let clause_end = ["order", "limit", "offset", "group", "returning", "for"];
    let open = |w: &&String| !clause_end.contains(&w.as_str());
    let mut indexed = words.iter().enumerate();
    indexed.any(|(at, word)| match word.as_str() {
        "where" => {
            let mut condition = words[at + 1..].iter().take_while(open);
            !condition.all(|w| w == "true" || w == "and")
        }
        "offset" => value(at) != Some(0),
        "limit" => value(at).is_none_or(|limit| rows >= limit),
        other => FILTERS.contains(&other),
    })
}

fn names_table(words: &[String], table: &str) -> bool {
    let bare = table.rsplit('.').next().unwrap_or(table);
    let public = format!("public.{table}");
    let named = |w: &String| w == table || w == &public || (bare == table && w == bare);
    words.iter().any(named)
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_ident(table: &str) -> String {
    table.split('.').map(ident).collect::<Vec<_>>().join(".")
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A `redis-cli` argument: double quoted, with `\xHH` for every byte that is
/// not plain printable ASCII.
fn redis_quote(text: &str) -> String {
    let escape = |byte: u8| match byte {
        b'"' | b'\\' => format!("\\{}", char::from(byte)),
        0x20..=0x7e => char::from(byte).to_string(),
        _ => format!("\\x{byte:02x}"),
    };
    format!("\"{}\"", text.bytes().map(escape).collect::<String>())
}

/// RFC 3339 in UTC from Unix milliseconds.
fn iso_from_ms(ms: i64) -> String {
    let (days, ms_of_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (secs, milli) = (ms_of_day / 1_000, ms_of_day % 1_000);
    let (h, m, s) = (secs / 3_600, secs / 60 % 60, secs % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use reproit_record::{Effect, OperationId};

    use super::*;
    use crate::test_support::{capture_with, http_input};

    #[allow(clippy::needless_pass_by_value)]
    fn query(sql: &str, params: Value, result: Value) -> (Call, Value) {
        let params = params.as_array().cloned().unwrap_or_default();
        (
            Call::Database {
                sql: sql.into(),
                params,
            },
            json!({ "ok": result }),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    fn cache(command: &str, args: &[&str], reply: Value) -> (Call, Value) {
        let args = args.iter().map(|a| json!(a)).collect();
        (
            Call::Cache {
                command: command.into(),
                args,
            },
            json!({ "ok": reply }),
        )
    }

    fn origin(name: &str, table: Option<&str>) -> Value {
        json!({"name": name, "table": table, "column": table.map(|_| name)})
    }

    fn capture(calls: Vec<(Call, Value)>) -> Capture {
        let effects = (calls.into_iter().enumerate())
            .map(|(seq, (call, result))| Effect::unkeyed(u32::try_from(seq).unwrap(), call, result))
            .collect();
        capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null)
    }

    fn schema() -> Schema {
        schema_with(false)
    }

    fn schema_with(shape_not_null: bool) -> Schema {
        let column = |name: &str, kind: &str, not_null: bool, default: bool| {
            json!({"name": name, "type": kind, "not_null": not_null, "has_default": default,
                   "generated": false, "enum_first": null})
        };
        Schema::parse(
            &json!([
                {"name": "items", "columns": [column("id", "bigint", true, true),
                    column("name", "text", true, false), column("stock", "integer", true, false),
                    column("note", "point", false, false)],
                 "primary_key": ["id"], "unique_keys": [["id"]],
                 "sequences": [{"column": "id", "sequence": "public.items_id_seq"}]},
                {"name": "users", "columns": [column("id", "bigint", true, true),
                    column("email", "text", true, false), column("name", "text", true, false),
                    column("shape", "point", shape_not_null, false)],
                 "primary_key": ["id"], "unique_keys": [["id"], ["email"]], "sequences": null},
            ])
            .to_string(),
        )
        .unwrap()
    }

    fn items_read() -> (Call, Value) {
        let rows = json!([{"id": 1, "name": "widget", "stock": 4}, {"id": 2, "name": "gizmo", "stock": 0}]);
        let origins = json!([
            origin("id", Some("items")),
            origin("name", Some("items")),
            origin("stock", Some("items"))
        ]);
        query(
            "SELECT id, name, stock FROM items WHERE id <= $1",
            json!([2]),
            json!({"rows": rows, "origins": origins, "server_version_num": 160_004}),
        )
    }

    fn live(sql: &str, params: Value, result: Value) -> SeededCall {
        let (call, result) = query(sql, params, result);
        SeededCall {
            operation_id: OperationId::startup(),
            seq: 0,
            call,
            result,
        }
    }

    /// Regression (step 13 acceptance): a capture that registered user 474
    /// and then read it seeded the row, so the replayed `INSERT` made user
    /// 475 and the login signed a token for the wrong user.
    #[test]
    fn a_row_the_capture_inserted_is_not_seeded() {
        let inserted = query(
            "INSERT INTO items (name, stock) VALUES ($1, $2) RETURNING id",
            json!(["widget", 4]),
            json!({"rows": [{"id": "474"}], "origins": [origin("id", Some("items"))]}),
        );
        let read = query(
            "SELECT id, name, stock FROM items WHERE id = $1",
            json!([474]),
            json!({"rows": [[474, "widget", 4]], "origins": [origin("id", Some("items")),
                   origin("name", Some("items")), origin("stock", Some("items"))]}),
        );
        let plan = Recorded::of(&capture(vec![inserted, read.clone()])).plan(&schema());
        assert!(!plan.sql.contains(r#""id":474"#), "{}", plan.sql);
        // The replayed insert gets the recorded ID.
        assert!(
            plan.sql
                .contains("SELECT setval('public.items_id_seq', 474, false);"),
            "{}",
            plan.sql
        );
        // A replayed read of the inserted row by a parameter of the insert
        // finds the row the replayed insert makes.
        let by_name = live(
            "SELECT id FROM items WHERE name = $1",
            json!(["widget"]),
            json!({"rows": [[474]], "origins": [origin("id", Some("items"))]}),
        );
        let mut unique_name = schema();
        let items = unique_name.tables.get_mut("items").unwrap();
        items
            .unique_keys
            .get_or_insert_with(Vec::new)
            .push(vec!["name".into()]);
        assert_eq!(plan.incomplete(&unique_name, &[by_name]), None);
        // A row read with no insert before it is still seeded.
        let plan = Recorded::of(&capture(vec![read])).plan(&schema());
        assert!(plan.sql.contains(r#""id":474"#), "{}", plan.sql);
    }

    #[test]
    fn reads_become_upserts_with_zeros_and_sequences() {
        let user = query(
            "SELECT id, email FROM users WHERE email = $1",
            json!(["a@example.test"]),
            json!({"rows": [[7, "a@example.test"]],
                   "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
        );
        let written = query(
            "UPDATE items SET stock = 9 WHERE id = 1 RETURNING stock",
            json!([]),
            json!({"rows": [{"stock": 9}], "origins": [origin("stock", Some("items"))]}),
        );
        let recorded = Recorded::of(&capture(vec![items_read(), written, user]));
        assert_eq!(recorded.major, Some(16));
        let plan = recorded.plan(&schema());
        assert!(
            plan.sql.contains(r#"{"id":1,"name":"widget","stock":4}"#),
            "{}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(r#""stock":9"#),
            "a written row is not initial state"
        );
        assert!(
            plan.sql
                .contains(r#"ON CONFLICT ("id") DO UPDATE SET "name" = EXCLUDED."name""#)
        );
        assert!(
            plan.sql
                .contains("setval('public.items_id_seq', max(\"id\"))")
        );
        // A NOT NULL column with no default gets a typed zero.
        assert!(
            plan.sql
                .contains(r#"{"email":"a@example.test","id":7,"name":""}"#)
        );
        assert_eq!(plan.incomplete, None);
        // A NOT NULL column with no default and no zero cannot be written.
        let strict = recorded.plan(&schema_with(true));
        assert!(strict.incomplete.unwrap().contains("users.shape"));
    }

    #[test]
    fn seeded_rows_and_keys_hold_their_limit() {
        let rows = |count: usize| {
            let rows: Vec<Value> = (0..count).map(|id| json!([id, "n", 1])).collect();
            let origins = json!([
                origin("id", Some("items")),
                origin("name", Some("items")),
                origin("stock", Some("items"))
            ]);
            Recorded::of(&capture(vec![query(
                "SELECT id, name, stock FROM items",
                json!([]),
                json!({"rows": rows, "origins": origins}),
            )]))
        };
        assert_eq!(rows(SEEDED_ROWS).plan(&schema()).incomplete, None);
        let above = rows(SEEDED_ROWS + 1).plan(&schema());
        assert!(above.incomplete.unwrap().contains("above the seeded limit"));
    }

    #[test]
    fn first_cache_reads_are_written_and_writes_are_left_to_replay() {
        let recorded = Recorded::of(&capture(vec![
            cache("GET", &["session:1"], json!("7")),
            cache("SET", &["summary", "{}"], json!("OK")),
            cache("GET", &["summary"], json!("{}")),
            cache("GET", &["missing"], Value::Null),
            cache("HGETALL", &["prefs"], json!({"theme": "dark \"x\""})),
        ]));
        let plan = recorded.plan(&Schema::default());
        assert_eq!(
            plan.redis,
            "\"SET\" \"session:1\" \"7\"\n\"HSET\" \"prefs\" \"theme\" \"dark \\\"x\\\"\"\n"
        );
    }

    #[test]
    fn live_calls_must_stay_within_what_the_capture_read() {
        let schema = schema();
        let user = query(
            "SELECT id, email FROM users WHERE id = $1",
            json!([7]),
            json!({"rows": [{"id": 7, "email": "a@example.test"}],
                   "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
        );
        let plan = Recorded::of(&capture(vec![items_read(), user])).plan(&schema);
        let stock = json!({"rows": [], "origins": [origin("stock", Some("items"))]});
        let fine = [
            live(
                "UPDATE items SET stock = stock - $1 WHERE id = $2 AND stock >= $1 RETURNING stock",
                json!([1, 1]),
                stock.clone(),
            ),
            live(
                "SELECT id FROM users WHERE email = $1",
                json!(["a@example.test"]),
                json!({"rows": []}),
            ),
            live(
                "INSERT INTO items (name, stock) VALUES ($1, $2)",
                json!(["x", 1]),
                json!({"rows": []}),
            ),
        ];
        assert_eq!(plan.incomplete(&schema, &fine), None);
        let missing = live("SELECT stock FROM items WHERE id = $1", json!([3]), stock);
        assert!(
            plan.incomplete(&schema, &[missing])
                .unwrap()
                .reason
                .contains("never read")
        );
        let sum = live(
            "SELECT sum(stock) FROM items",
            json!([]),
            json!({"rows": [{"sum": 4}], "origins": [origin("sum", None)]}),
        );
        assert!(
            plan.incomplete(&schema, std::slice::from_ref(&sum))
                .unwrap()
                .reason
                .contains("computed column")
        );
        let unread = live(
            "SELECT id, name FROM users WHERE id = $1",
            json!([7]),
            json!({"rows": [{"id": 7, "name": ""}], "origins": [origin("id", Some("users")), origin("name", Some("users"))]}),
        );
        assert!(
            plan.incomplete(&schema, &[unread])
                .unwrap()
                .reason
                .contains("users.name")
        );
        // A table that a query read in full is known in full.
        let all = query(
            "SELECT id, name, stock FROM items ORDER BY id",
            json!([]),
            json!({"rows": [], "origins": [origin("id", Some("items"))]}),
        );
        let full = Recorded::of(&capture(vec![all])).plan(&schema);
        assert_eq!(full.incomplete(&schema, &[sum]), None);
    }

    /// Decision 178: the read where seeded replay stopped takes rows of its
    /// table. They become seed rows, so the same read is then complete.
    #[test]
    fn answered_rows_are_seeded_and_complete_the_read() {
        let schema = schema();
        let mut recorded = capture(vec![items_read()]);
        let stock = json!({"rows": [{"stock": 7}], "origins": [origin("stock", Some("items"))]});
        let new_read = live("SELECT stock FROM items WHERE id = $1", json!([3]), stock);
        let plan = Recorded::of(&recorded).plan(&schema);
        let stopped = plan
            .incomplete(&schema, std::slice::from_ref(&new_read))
            .unwrap();
        let unrecorded = stopped.unrecorded.unwrap();
        assert_eq!(unrecorded.table.as_ref().unwrap().name, "items");
        let table = unrecorded.table.unwrap();
        let rows = json!({"ok": {"rows": [{"id": 3, "name": "bolt", "stock": 7}]}});
        let stored = answer_rows(&recorded, &table, &new_read.call, &rows).unwrap();
        assert_eq!(stored["ok"]["origins"][0]["table"], "items");
        let mut effect = Effect::new(1, new_read.call.clone(), stored);
        effect.answered = true;
        recorded.target.effects.push(effect);
        let plan = Recorded::of(&recorded).plan(&schema);
        assert!(
            plan.sql.contains(r#"{"id":3,"name":"bolt","stock":7}"#),
            "{}",
            plan.sql
        );
        assert_eq!(plan.incomplete(&schema, &[new_read]), None);
    }

    #[test]
    fn answered_rows_never_hide_a_recorded_row_and_fit_the_table() {
        let schema = schema();
        let user = query(
            "SELECT id, email FROM users WHERE id = $1",
            json!([7]),
            json!({"rows": [[7, "a@example.test"]],
                   "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
        );
        let recorded = capture(vec![items_read(), user]);
        let read = |sql: &str, param: Value| query(sql, json!([param]), json!({})).0;
        let answer = |table: &str, call: &Call, rows: Value| {
            let table = &schema.tables[table];
            answer_rows(&recorded, table, call, &json!({"ok": {"rows": rows}})).unwrap_err()
        };
        let by_id = read("SELECT stock FROM items WHERE id = $1", json!(1));
        let hides = answer("items", &by_id, json!([{"id": 1, "name": "x", "stock": 0}]));
        assert!(hides.contains("never hides a recorded row"), "{hides}");
        // A unique key other than the primary key also counts.
        let by_email = read(
            "SELECT id FROM users WHERE email = $1",
            json!("a@example.test"),
        );
        let hides = answer(
            "users",
            &by_email,
            json!([{"id": 8, "email": "a@example.test"}]),
        );
        assert!(hides.contains("never hides a recorded row"), "{hides}");
        let by_id = read("SELECT stock FROM items WHERE id = $1", json!(3));
        let unknown = answer("items", &by_id, json!([{"id": 3, "colour": "red"}]));
        assert!(unknown.contains("items has no column colour"), "{unknown}");
        let keyless = answer("items", &by_id, json!([{"name": "bolt"}]));
        assert!(keyless.contains("primary key column id"), "{keyless}");
        let elsewhere = answer("items", &by_id, json!([{"id": 4, "name": "bolt"}]));
        assert!(elsewhere.contains("that the query asks for"), "{elsewhere}");
        let twice = answer("items", &by_id, json!([{"id": 3}, {"id": 3}]));
        assert!(twice.contains("never hides"), "{twice}");
        let write = read("UPDATE items SET stock = 0 WHERE id = $1", json!(3));
        let write = answer("items", &write, json!([{"id": 3}]));
        assert!(write.contains("a write takes no answer"), "{write}");
        // Seeding refuses a row that would hide a recorded one, also when
        // the capture was edited by hand.
        let mut edited = recorded.clone();
        let rows = json!({"ok": {"rows": [{"id": 1, "name": "x"}],
            "origins": [origin("id", Some("items")), origin("name", Some("items"))]}});
        let mut effect = Effect::new(2, by_id, rows);
        effect.answered = true;
        edited.target.effects.push(effect);
        let plan = Recorded::of(&edited).plan(&schema);
        assert!(
            plan.incomplete
                .unwrap()
                .contains("never hides a recorded row")
        );
        assert!(!plan.sql.contains(r#""name":"x""#), "{}", plan.sql);
    }

    #[test]
    fn filters_that_cut_nothing_still_read_in_full() {
        let full = |sql: &str, params: Value, rows: usize| {
            let words = words(sql);
            !is_filtered(&words, params.as_array().unwrap(), rows)
        };
        let prisma = r#"SELECT "public"."items"."id" FROM "public"."items" WHERE 1=1 ORDER BY "public"."items"."id" ASC OFFSET $1"#;
        assert!(full(prisma, json!(["0"]), 2));
        assert!(!full(prisma, json!(["5"]), 2));
        assert!(full("SELECT id FROM items LIMIT $1", json!([10]), 2));
        assert!(!full("SELECT id FROM items LIMIT $1", json!([2]), 2));
        assert!(!full("SELECT id FROM items LIMIT 2", json!([]), 2));
        assert!(!full(
            r#"SELECT id FROM items WHERE ("id" = $1 AND 1=1)"#,
            json!([1]),
            1
        ));
        assert!(!full(
            "SELECT id FROM items i JOIN users u ON u.id = i.id",
            json!([]),
            1
        ));
        assert!(full("SELECT id, name FROM items ORDER BY id", json!([]), 0));
    }

    #[test]
    fn values_take_the_form_postgres_reads() {
        assert_eq!(
            seed_value(&json!({"$date_ms": 1_700_000_000_123_i64})),
            json!("2023-11-14T22:13:20.123Z")
        );
        assert_eq!(
            seed_value(&json!({"$date_ms": -1})),
            json!("1969-12-31T23:59:59.999Z")
        );
        assert_eq!(seed_value(&json!({"$bytes": "AAE="})), json!("\\x0001"));
        assert_eq!(
            key_text(&json!({"$bigint": "9007199254740993"})).unwrap(),
            "9007199254740993"
        );
        assert_eq!(
            words("select \"Items\".x from t where y = 'a''where'"),
            ["select", "items", ".x", "from", "t", "where", "y"]
        );
    }
}
