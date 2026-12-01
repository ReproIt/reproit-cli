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

use crate::serve::SeededCall;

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

#[derive(Clone, Debug, Deserialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    pub primary_key: Option<Vec<String>>,
    /// Every unique key with plain columns, the primary key too.
    pub unique_keys: Option<Vec<Vec<String>>>,
    pub sequences: Option<Vec<Sequence>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub not_null: bool,
    pub has_default: bool,
    pub generated: bool,
    pub enum_first: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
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

    fn key_of(&self, table: &str) -> &[String] {
        let table = self.tables.get(table);
        table
            .and_then(|t| t.primary_key.as_deref())
            .unwrap_or_default()
    }
}

/// One value of a cache key, as a read returned it.
#[derive(Clone, Debug, PartialEq)]
enum Cached {
    Text(String),
    Hash(Vec<(String, String)>),
}

/// The state a capture read, in recorded order.
#[derive(Clone, Debug, Default)]
pub struct Recorded {
    /// The columns of one table row from one result row.
    rows: Vec<(String, Map<String, Value>)>,
    /// Tables that a query read with no filter.
    full: BTreeSet<String>,
    keys: Vec<(String, Cached)>,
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
    full: BTreeSet<String>,
    /// For each table, each seeded row by its primary key.
    seeded: BTreeMap<String, BTreeMap<Vec<String>, Map<String, Value>>>,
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
        let mut touched = BTreeSet::new();
        for effect in operations.iter().flat_map(|operation| &operation.effects) {
            let Some(result) = effect.result.get("ok") else {
                continue;
            };
            match &effect.call {
                Call::Database { sql, params } => recorded.database(sql, params, result),
                Call::Cache { command, args } => {
                    recorded.cache(command, args, result, &mut touched);
                }
                _ => {}
            }
        }
        recorded
    }

    fn database(&mut self, sql: &str, params: &[Value], result: &Value) {
        let origins = result["origins"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(version) = result["server_version_num"].as_u64() {
            self.major.get_or_insert(version / 10_000);
        }
        let words = words(sql);
        if words.first().map(String::as_str) != Some("select") || origins.is_empty() {
            return;
        }
        let tables: BTreeSet<&str> = origins.iter().filter_map(|o| o["table"].as_str()).collect();
        let rows = result["rows"].as_array().map_or(0, Vec::len);
        if tables.len() == 1 && !is_filtered(&words, params, rows) {
            self.full.extend(tables.iter().map(|t| (*t).to_owned()));
        }
        let names: Vec<&str> = origins
            .iter()
            .map(|o| o["name"].as_str().unwrap_or(""))
            .collect();
        let empty = Vec::new();
        for row in result["rows"].as_array().unwrap_or(&empty) {
            let mut by_table: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
            for (index, origin) in origins.iter().enumerate() {
                let (Some(table), Some(column)) =
                    (origin["table"].as_str(), origin["column"].as_str())
                else {
                    continue;
                };
                // An object row keeps one value per name, so a name that two
                // columns share has no reliable value.
                let value = match row {
                    Value::Array(items) => items.get(index),
                    _ if names.iter().filter(|n| **n == names[index]).count() > 1 => None,
                    _ => row.get(names[index]),
                };
                if let Some(value) = value {
                    let columns = by_table.entry(table).or_default();
                    columns.insert(column.to_owned(), seed_value(value));
                }
            }
            let rows = by_table
                .into_iter()
                .map(|(t, columns)| (t.to_owned(), columns));
            self.rows.extend(rows);
        }
    }

    fn cache(
        &mut self,
        command: &str,
        args: &[Value],
        reply: &Value,
        touched: &mut BTreeSet<String>,
    ) {
        let command = command.to_ascii_uppercase();
        let texts: Vec<String> = args.iter().map(text_of).collect();
        let keys: Vec<&String> = match command.as_str() {
            "MGET" => texts.iter().collect(),
            _ => texts.first().into_iter().collect(),
        };
        let mut found = Vec::new();
        for (index, key) in keys.iter().enumerate() {
            // A key that a recorded write made first is made again by replay.
            if !touched.insert((*key).clone()) || !CACHE_READS.contains(&command.as_str()) {
                continue;
            }
            let value = match command.as_str() {
                "MGET" => reply
                    .get(index)
                    .filter(|v| !v.is_null())
                    .map(|v| Cached::Text(text_of(v))),
                "HGET" => texts
                    .get(1)
                    .zip(reply_text(reply))
                    .map(|(f, v)| Cached::Hash(vec![(f.clone(), v)])),
                "HGETALL" => reply.as_object().filter(|m| !m.is_empty()).map(|fields| {
                    Cached::Hash(
                        fields
                            .iter()
                            .map(|(f, v)| (f.clone(), text_of(v)))
                            .collect(),
                    )
                }),
                _ => reply_text(reply).map(Cached::Text),
            };
            found.extend(value.map(|v| ((*key).clone(), v)));
        }
        self.keys.extend(found);
    }

    /// The SQL and Redis commands that write the recorded state into a
    /// database with `schema`.
    pub fn plan(&self, schema: &Schema) -> Plan {
        let mut plan = Plan {
            full: self.full.clone(),
            ..Plan::default()
        };
        let mut rows: BTreeMap<&str, BTreeMap<Vec<String>, Map<String, Value>>> = BTreeMap::new();
        for (table, columns) in &self.rows {
            let key_columns = schema.key_of(table);
            let key: Option<Vec<String>> = (!key_columns.is_empty())
                .then(|| {
                    key_columns
                        .iter()
                        .map(|c| columns.get(c).and_then(key_text))
                        .collect()
                })
                .flatten();
            let Some(key) = key else { continue };
            let row = rows.entry(table).or_default().entry(key).or_default();
            for (column, value) in columns {
                row.entry(column.clone()).or_insert_with(|| value.clone());
            }
        }
        let count = rows.values().map(BTreeMap::len).sum::<usize>() + self.keys.len();
        if count > SEEDED_ROWS {
            plan.incomplete = Some(format!(
                "the capture read {count} rows and cache keys, above the seeded limit of {SEEDED_ROWS}"
            ));
            return plan;
        }
        plan.sql
            .push_str("BEGIN;\nSET LOCAL session_replication_role = replica;\n");
        for (table, table_rows) in &rows {
            let Some(definition) = schema.tables.get(*table) else {
                continue;
            };
            for (key, columns) in table_rows {
                match insert(definition, columns) {
                    Ok(statement) => plan.sql.push_str(&statement),
                    Err(reason) => plan.incomplete = Some(reason),
                }
                let seeded = plan.seeded.entry((*table).to_owned()).or_default();
                seeded.insert(key.clone(), columns.clone());
            }
            for sequence in definition.sequences.as_deref().unwrap_or_default() {
                let _ = writeln!(
                    plan.sql,
                    "SELECT setval({}, max({})) FROM {} HAVING max({}) IS NOT NULL;",
                    literal(&sequence.sequence),
                    ident(&sequence.column),
                    table_ident(table),
                    ident(&sequence.column),
                );
            }
        }
        plan.sql.push_str("COMMIT;\n");
        for (key, value) in &self.keys {
            let line = match value {
                Cached::Text(text) => vec!["SET", key, text],
                Cached::Hash(fields) => std::iter::once("HSET")
                    .chain(std::iter::once(key.as_str()))
                    .chain(fields.iter().flat_map(|(f, v)| [f.as_str(), v.as_str()]))
                    .collect(),
            };
            let quoted: Vec<String> = line.iter().map(|word| redis_quote(word)).collect();
            plan.redis.push_str(&quoted.join(" "));
            plan.redis.push('\n');
        }
        plan
    }
}

impl Plan {
    /// Why the live calls of a seeded replay can depend on state the capture
    /// never read (decision 96), if they can.
    pub fn incomplete(&self, schema: &Schema, calls: &[SeededCall]) -> Option<String> {
        if let Some(reason) = &self.incomplete {
            return Some(reason.clone());
        }
        calls
            .iter()
            .find_map(|call| self.call_incomplete(schema, call))
    }

    fn call_incomplete(&self, schema: &Schema, seeded: &SeededCall) -> Option<String> {
        let Call::Database { sql, params } = &seeded.call else {
            return None;
        };
        let words = words(sql);
        if !words.first().is_some_and(|w| READS.contains(&w.as_str())) {
            return None;
        }
        let summary = seeded.call.summary();
        let params: BTreeSet<String> = params.iter().filter_map(key_text).collect();
        let result = seeded.result.get("ok").unwrap_or(&Value::Null);
        let origins = result["origins"].as_array().map_or(&[][..], Vec::as_slice);
        let computed = origins.iter().any(|o| o["table"].is_null());
        for table in schema.tables.keys().filter(|t| names_table(&words, t)) {
            if self.full.contains(table) {
                continue;
            }
            if computed {
                return Some(format!(
                    "{summary}: a computed column over {table}, whose rows the capture read only in part"
                ));
            }
            let unique = schema.tables[table]
                .unique_keys
                .as_deref()
                .unwrap_or_default();
            let rows = self
                .seeded
                .get(table)
                .into_iter()
                .flat_map(BTreeMap::values);
            let addressed = rows.into_iter().any(|row| {
                unique.iter().any(|key| {
                    let part = |column: &String| row.get(column).and_then(key_text);
                    key.iter()
                        .all(|column| part(column).is_some_and(|p| params.contains(&p)))
                })
            });
            if !addressed {
                return Some(format!(
                    "{summary}: it can read rows of {table} that the capture never read \
                     (no parameter is the key of a seeded row)"
                ));
            }
        }
        self.unseeded_column(schema, origins, result, &summary)
    }

    /// A result value from a seeded row that the capture never read: it holds
    /// a default or a typed zero.
    fn unseeded_column(
        &self,
        schema: &Schema,
        origins: &[Value],
        result: &Value,
        summary: &str,
    ) -> Option<String> {
        let names: Vec<&str> = origins
            .iter()
            .map(|o| o["name"].as_str().unwrap_or(""))
            .collect();
        let empty = Vec::new();
        for row in result["rows"].as_array().unwrap_or(&empty) {
            let value_of = |index: usize| match row {
                Value::Array(items) => items.get(index),
                _ => row.get(names[index]),
            };
            for (index, origin) in origins.iter().enumerate() {
                let (Some(table), Some(column)) =
                    (origin["table"].as_str(), origin["column"].as_str())
                else {
                    continue;
                };
                let Some(rows) = self.seeded.get(table) else {
                    continue;
                };
                let key: Option<Vec<String>> = schema
                    .key_of(table)
                    .iter()
                    .map(|key_column| {
                        let at = origins.iter().position(|o| {
                            o["table"].as_str() == Some(table)
                                && o["column"].as_str() == Some(key_column)
                        })?;
                        value_of(at).and_then(key_text)
                    })
                    .collect();
                let columns = key.as_ref().and_then(|key| rows.get(key));
                if columns.is_some_and(|columns| !columns.contains_key(column))
                    && value_of(index).is_some()
                {
                    return Some(format!(
                        "{summary}: {table}.{column} of a seeded row was never read, so it holds a default"
                    ));
                }
            }
        }
        None
    }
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
    let conflict = if updates.is_empty() {
        "DO NOTHING".to_owned()
    } else {
        format!("DO UPDATE SET {}", updates.join(", "))
    };
    let keys: Vec<String> = key.iter().map(|k| ident(k)).collect();
    let (target, list) = (table_ident(&table.name), names.join(", "));
    let json = literal(&Value::Object(values).to_string());
    Ok(format!(
        "INSERT INTO {target} ({list}) OVERRIDING SYSTEM VALUE SELECT {list} FROM \
         jsonb_populate_record(NULL::{target}, {json}::jsonb) ON CONFLICT ({}) {conflict};\n",
        keys.join(", ")
    ))
}

/// The typed zero of a column type, or `None` for a type with no obvious one.
fn zero(column: &Column) -> Option<Value> {
    let kind = column.type_name.as_str();
    if let Some(label) = &column.enum_first {
        return Some(json!(label));
    }
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    Some(if kind.ends_with("[]") {
        json!([])
    } else if starts(&[
        "smallint", "integer", "bigint", "numeric", "real", "double", "money",
    ]) {
        json!(0)
    } else if starts(&["text", "character", "citext", "name"]) {
        json!("")
    } else if kind == "boolean" {
        json!(false)
    } else if kind == "date" {
        json!("1970-01-01")
    } else if starts(&["timestamp"]) {
        json!("1970-01-01 00:00:00+00")
    } else if starts(&["time"]) {
        json!("00:00:00")
    } else if kind == "interval" {
        json!("0")
    } else if kind == "uuid" {
        json!("00000000-0000-0000-0000-000000000000")
    } else if kind == "json" || kind == "jsonb" {
        json!({})
    } else if kind == "bytea" {
        json!("\\x")
    } else {
        return None;
    })
}

/// A recorded value in the form Postgres reads from JSON. The Node.js SDK
/// tags dates, bytes, and big integers (decision 82).
fn seed_value(value: &Value) -> Value {
    if let Some(ms) = value.get("$date_ms").and_then(Value::as_i64) {
        return json!(iso_from_ms(ms));
    }
    if let Some(text) = ["$date", "$bigint"]
        .iter()
        .find_map(|tag| value.get(*tag)?.as_str())
    {
        return json!(text);
    }
    if let Some(data) = value.get("$bytes").and_then(Value::as_str) {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap_or_default();
        return json!(format!("\\x{}", hex::encode(bytes)));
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

fn reply_text(reply: &Value) -> Option<String> {
    (!reply.is_null()).then(|| text_of(reply))
}

/// The lowercase words of a SQL text, outside string literals. A quoted
/// identifier is one word, a placeholder keeps its `$`, and `1=1` reads as
/// `true`.
fn words(sql: &str) -> Vec<String> {
    let sql = sql.replace("1=1", " true ").replace("1 = 1", " true ");
    let mut words = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            while chars.next().is_some_and(|c| c != '\'') {}
        } else if c == '"' {
            let word: String = chars.by_ref().take_while(|c| *c != '"').collect();
            words.push(word.to_ascii_lowercase());
        } else if c.is_alphanumeric() || c == '_' || c == '.' || c == '$' {
            let mut word = c.to_string();
            while let Some(&next) = chars
                .peek()
                .filter(|n| n.is_alphanumeric() || **n == '_' || **n == '.')
            {
                word.push(next);
                chars.next();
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
    words
        .iter()
        .enumerate()
        .any(|(at, word)| match word.as_str() {
            "where" => {
                let condition = words[at + 1..]
                    .iter()
                    .take_while(|w| !clause_end.contains(&w.as_str()));
                !condition.into_iter().all(|w| w == "true" || w == "and")
            }
            "offset" => value(at) != Some(0),
            "limit" => value(at).is_none_or(|limit| rows >= limit),
            other => FILTERS.contains(&other),
        })
}

fn names_table(words: &[String], table: &str) -> bool {
    let bare = table.rsplit('.').next().unwrap_or(table);
    let public = format!("public.{table}");
    words
        .iter()
        .any(|w| w == table || w == &public || (bare == table && w == bare))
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
    let mut quoted = String::from("\"");
    for byte in text.bytes() {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            0x20..=0x7e => quoted.push(char::from(byte)),
            _ => {
                let _ = write!(quoted, "\\x{byte:02x}");
            }
        }
    }
    quoted.push('"');
    quoted
}

/// RFC 3339 in UTC from Unix milliseconds.
fn iso_from_ms(ms: i64) -> String {
    let (days, ms_of_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s, milli) = (
        ms_of_day / 3_600_000,
        ms_of_day / 60_000 % 60,
        ms_of_day / 1_000 % 60,
        ms_of_day % 1_000,
    );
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
