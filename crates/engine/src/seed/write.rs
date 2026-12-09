//! The SQL and Redis commands that write the recorded state into the seeded servers (decision 95).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use reproit_record::{System, limits::SEEDED_ROWS};
use serde_json::{Map, Value, json};

use super::keys::KeyIndex;
use super::stand_in::{self, StandIns};
use super::{Column, Plan, Read, Recorded, Schema, Table, mysql, reach};

impl Recorded {
    /// The SQL and Redis commands that write the recorded state into a database with `schema`.
    pub fn plan(&self, schema: &Schema) -> Plan {
        if let Some(named) = mysql::name_insert_ids(self, schema) {
            return named.plan(schema);
        }
        let mut plan = Plan {
            system: self.system,
            full: self.full.clone(),
            results: self.results.clone(),
            absent: reach::Absent::of(schema, &self.empty_reads),
            places: self.places.clone(),
            ..Plan::default()
        };
        for (table, columns) in &self.created {
            let rows = plan.created.entry(table.clone()).or_default();
            rows.push(columns.clone());
        }
        self.place_reads(schema, &mut plan);
        self.seed_answered(schema, &mut plan);
        let count = self.writes.len() + plan.seeded.values().map(BTreeMap::len).sum::<usize>();
        if count > SEEDED_ROWS {
            plan.incomplete = Some(format!(
                "the capture read {count} rows and cache keys, above the seeded limit of {SEEDED_ROWS}"
            ));
            return plan;
        }
        plan.redis = self.writes.concat();
        let form = match self.system {
            System::Mysql => mysql::form,
            _ => stand_in::postgres_form,
        };
        match StandIns::fill(schema, &mut plan.seeded, &self.created, form) {
            Ok(stand_ins) => plan.stand_ins = stand_ins,
            Err(reason) => plan.incomplete = Some(reason),
        }
        if self.system == System::Mysql {
            return mysql::with_script(plan, schema, &self.created);
        }
        plan.sql = String::from("BEGIN;\nSET LOCAL session_replication_role = replica;\n");
        plan.sql += &super::schema::widened(schema, table_ident);
        let stand_ins = stand_in::unread(schema, &plan.seeded, stand_in::postgres_form);
        for (table, rows) in &plan.seeded {
            let (definition, target) = (&schema.tables[table], table_ident(table));
            for (key, columns) in rows {
                let filled = stand_ins.get(table).and_then(|rows| rows.get(key));
                match insert(definition, columns, filled.unwrap_or(&Map::new())) {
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
        // the first recorded value next. As MySQL does, it never gives a
        // value that a seeded row holds: a row that another session made in
        // production, or an answer, would make the replayed insert fail
        // (decision 304).
        for (table, definition) in &schema.tables {
            for sequence in definition.sequences.as_deref().unwrap_or_default() {
                let values = self.created.iter().filter(|(t, _)| t == table);
                // Node.js gives a bigint as a string.
                let number = |v: &Value| v.as_i64().or_else(|| v.as_str()?.parse().ok());
                let values = values.filter_map(|(_, c)| number(c.get(&sequence.column)?));
                if let Some(first) = values.min().filter(|first| *first > 0) {
                    let (name, column) = (literal(&sequence.sequence), ident(&sequence.column));
                    let _ = writeln!(
                        plan.sql,
                        "SELECT setval({name}, greatest({first}, (SELECT coalesce(max({column}) \
                         + 1, 1) FROM {})), false);",
                        table_ident(table)
                    );
                }
            }
        }
        plan.sql.push_str("COMMIT;\n");
        plan
    }

    /// Adds each read row to the plan by its primary key: its own, or the
    /// key of a recorded row with the same unique key (decision 183). A row
    /// that a replayed insert makes again is left to it, and a row with no
    /// known key cannot be placed.
    fn place_reads(&self, schema: &Schema, plan: &mut Plan) {
        for (table, columns) in &self.created {
            plan.made.add(schema, table, columns);
        }
        let reads: Vec<(&Read, Map<String, Value>)> = (self.rows.iter())
            .map(|read| (read, read.keyed(schema.tables.get(&read.table))))
            .collect();
        for (read, row) in &reads {
            plan.known.add(schema, &read.table, row);
        }
        plan.reads.clone_from(&self.reads);
        for (read, columns) in reads {
            let table = &read.table;
            if !schema.tables.contains_key(table) {
                plan.missing.get_or_insert_with(|| table.clone());
                continue;
            }
            if plan.made.holds(schema, table, &columns) {
                continue;
            }
            let Some(key) = plan.known.primary(schema, table, &columns) else {
                plan.unplaced.insert(read.call_key.clone(), table.clone());
                continue;
            };
            let row = plan.seeded.entry(table.clone()).or_default();
            let row = row.entry(key).or_default();
            for (column, value) in columns {
                row.entry(column).or_insert(value);
            }
        }
    }

    /// Adds the answered rows to the plan. A row with the key of a row that
    /// the capture read or made stays as recorded, so an answer never hides
    /// it: the live result shows whether they agree (decision 293).
    fn seed_answered(&self, schema: &Schema, plan: &mut Plan) {
        plan.answered.clone_from(&self.answered);
        for (table, columns) in self.answered.values().flatten() {
            if !schema.tables.contains_key(table) {
                plan.missing.get_or_insert_with(|| table.clone());
                continue;
            }
            let holds = |index: &&KeyIndex| index.holds(schema, table, columns);
            if [&plan.known, &plan.made].iter().any(holds) {
                continue;
            }
            let Some(key) = schema.row_key(table, columns) else {
                plan.incomplete = Some(format!("an answered row of {table} has no primary key"));
                continue;
            };
            let rows = plan.seeded.entry(table.clone()).or_default();
            rows.entry(key).or_insert_with(|| columns.clone());
        }
    }
}

/// The `INSERT` of one seeded row: recorded columns, then for each `NOT NULL`
/// column with no default that no read returned, its stand-in in `filled`
/// (decision 319) or a typed zero.
fn insert(
    table: &Table,
    recorded: &Map<String, Value>,
    filled: &Map<String, Value>,
) -> Result<String, String> {
    let mut values = Map::new();
    for column in table.columns.iter().filter(|c| !c.generated) {
        let value = match recorded.get(&column.name) {
            Some(value) => value.clone(),
            None if column.not_null && !column.has_default => {
                let (name, kind) = (&column.name, &column.type_name);
                let never = format!("column {}.{name} of type {kind} was never read", table.name);
                let filled = filled.get(name).cloned().or_else(|| zero(column));
                filled.ok_or_else(|| format!("{never} and has no default or zero value"))?
            }
            None => continue,
        };
        values.insert(column.name.clone(), value);
    }
    let names: Vec<String> = values.keys().map(|n| ident(n)).collect();
    let key = table.primary_key.as_deref().unwrap_or_default();
    // A typed zero only fills a new row: it never replaces a value the startup wrote.
    let replaced = |name: &&String| !key.contains(name) && recorded.contains_key(*name);
    let assign = |name: &String| format!("{0} = EXCLUDED.{0}", ident(name));
    let updates: Vec<String> = values.keys().filter(replaced).map(assign).collect();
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

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_ident(table: &str) -> String {
    table.split('.').map(ident).collect::<Vec<_>>().join(".")
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
