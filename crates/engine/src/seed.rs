//! Seeded replay: the state a capture read, and what it cannot know.
//! `Recorded::of` collects the rows that reads returned (decision 93), the tables
//! read in full, and the cache keys whose first command was a read. `Recorded::plan`
//! writes them as SQL and Redis commands (decision 95), and `Plan::incomplete`
//! applies decision 96 to the live calls. `mongodb` is the MongoDB seed part
//! (decision 228). The CLI runs the servers: nothing here does I/O.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Call, Capture, Operation, System};
use serde_json::{Map, Value, json};

use crate::redact::is_masked;

mod answer;
mod incomplete;
mod keys;
pub mod mongodb;
mod mysql;
mod outage;
mod pending;
mod reach;
mod schema;
mod stand_in;
mod write;

pub use answer::{
    ENV_SEEDED_SERVED, Served, answer_result, answer_rows, answerable_read, result_columns, serves,
};
use keys::{KeyIndex, Read};
pub use mysql::SCHEMA_QUERY as MYSQL_SCHEMA_QUERY;
pub use outage::server_failure;
pub use pending::{Holds, MYSQL_HELD, POSTGRES_HELD, locks_hold};
pub use schema::{Column, SCHEMA_QUERY, Schema, Sequence, Table};
use schema::{same_key, unique_keys};
pub use stand_in::StandIns;

/// What an answer gives for a read where seeded replay stopped (decisions
/// 178 and 268).
#[derive(Clone, Debug, PartialEq)]
pub enum Unread {
    /// Rows of a table.
    Rows(Table),
    /// Documents of a MongoDB collection, by database and collection.
    Documents(String, String),
    /// The result of a read with a computed column over rows that the capture
    /// read in part: the live result, whose rows the answer replaces (314).
    Result(Value),
}

/// The state a capture read, in recorded order.
#[derive(Clone, Debug, Default)]
pub struct Recorded {
    rows: Vec<Read>,
    /// The call key of each read that gave rows.
    reads: BTreeSet<String>,
    /// Tables that a query read with no filter.
    full: BTreeSet<String>,
    /// One `redis-cli` line for each cache key whose first command was a read.
    writes: Vec<String>,
    touched: BTreeSet<String>,
    /// The rows an `INSERT ... RETURNING` made. Replay makes them again, so they are not seeded.
    created: Vec<(String, Map<String, Value>)>,
    /// The rows of each answer by the call key of its read (decisions 178
    /// and 293). They never hide a recorded row.
    answered: Answered,
    /// The recorded result of each `SELECT` at its place (decision 186).
    results: reach::Results,
    /// The `SELECT`s that found no row before any write of the capture.
    empty_reads: Vec<(String, Vec<Value>)>,
    /// Each operation by its ID, as a reason names it.
    places: BTreeMap<String, String>,
    /// The recorded Postgres major version.
    pub major: Option<u64>,
    /// The SQL system that seeded replay seeds (the first in the capture).
    pub system: System,
}

/// Table rows by the call key of the answered read that gave them.
type Answered = BTreeMap<String, Vec<(String, Map<String, Value>)>>;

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
    /// The primary key of each recorded row by its unique keys, and of each
    /// row that the replayed inserts make.
    known: KeyIndex,
    made: KeyIndex,
    answered: Answered,
    reads: BTreeSet<String>,
    /// The reads whose rows have no known primary key, by call key, with
    /// their table. They are not seeded.
    unplaced: BTreeMap<String, String>,
    results: reach::Results,
    absent: reach::Absent,
    places: BTreeMap<String, String>,
    system: System,
    /// The stand-in of each mask in a typed column (decision 325).
    pub stand_ins: StandIns,
}

impl Plan {
    /// The rows and cache keys that the plan writes.
    pub fn rows(&self) -> usize {
        self.redis.lines().count() + self.seeded.values().map(BTreeMap::len).sum::<usize>()
    }
}

/// Words that make a query read only part of a table. `where`, `limit`, and
/// `offset` are judged apart (`is_filtered`).
const FILTERS: &[&str] = &["fetch", "having", "join", "union", "intersect", "except"];
const CACHE_READS: &[&str] = &["GET", "MGET", "HGET", "HGETALL"];

impl Recorded {
    pub fn of(capture: &Capture) -> Recorded {
        let mut operations: Vec<&Operation> = capture.operations().collect();
        operations.sort_by_key(|operation| operation.span.map(|span| span.start_us));
        // The target's SQL system is seeded, else the capture's first one.
        let mut recorded = Recorded::default();
        let sql = |s: System| matches!(s, System::Postgres | System::Mysql).then_some(s);
        let target = std::iter::once(&capture.target).chain(operations.iter().copied());
        let mut effects = target.flat_map(|operation| &operation.effects);
        let found = effects.find_map(|e| sql(e.call.statement()?.0));
        recorded.system = found.unwrap_or_default();
        let system = recorded.system;
        // Each seed part takes the calls of its own system.
        for effect in operations.iter().flat_map(|operation| &operation.effects) {
            let ok = effect.result().get("ok");
            match (sql_of(&effect.call, system), effect.call.statement(), ok) {
                // A served answer is a result, not seed state (decision 314).
                (Some(_), _, Some(_)) if serves(effect) => {}
                (Some(_), _, Some(ok)) if effect.is_answer() => {
                    let rows = recorded.answered.entry(effect.call.key()).or_default();
                    rows.extend(result_rows(ok));
                }
                (Some((sql, params)), _, Some(_)) => {
                    let ok = ok_of(&effect.call, effect.result());
                    recorded.database(&effect.call, &sql, params, &ok);
                }
                (None, Some((System::Redis, command, args)), Some(ok)) => {
                    recorded.cache(command, args, ok);
                }
                _ => {}
            }
        }
        recorded.results = reach::Results::of(capture, system);
        recorded.empty_reads = reach::empty_reads(capture, system);
        recorded.places = reach::places(capture);
        recorded
    }

    fn database(&mut self, call: &Call, sql: &str, params: &[Value], result: &Value) {
        let major = result["server_version_num"].as_u64().map(|v| v / 10_000);
        self.major = self.major.or(major);
        let words = words(sql);
        let verb = words.first().map_or("", String::as_str);
        self.created.extend(made_rows(sql, params, result));
        let origins = items(&result["origins"]);
        if verb != "select" || origins.is_empty() {
            return;
        }
        let tables = origin_tables(origins);
        let (rows, one_table) = (items(&result["rows"]).len(), tables.len() == 1);
        if one_table && !is_filtered(&words, params, rows) {
            self.full.extend(tables.iter().map(|t| (*t).to_owned()));
        }
        let call_key = call.key();
        self.reads.insert(call_key.clone());
        // A bound value belongs to the one table that the query reads.
        let bound = keys::bound(sql, params).into_iter().filter(|_| one_table);
        let bound: Map<String, Value> = bound.collect();
        self.rows
            .extend(result_rows(result).map(|(table, columns)| Read {
                table,
                columns,
                bound: bound.clone(),
                call_key: call_key.clone(),
            }));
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
            let first = self.touched.insert(key.clone()) && CACHE_READS.contains(&command.as_str());
            if let Some((verb, values)) = first.then(|| write(index)).flatten() {
                let words = [verb.to_owned(), key.clone()].into_iter().chain(values);
                let quoted: Vec<String> = words.map(|word| redis_quote(&word)).collect();
                self.writes.push(quoted.join(" ") + "\n");
            }
        }
    }
}

/// The rows that an insert made: the rows that it returned, or the MySQL
/// `$insert_id` row. An upsert can return a row that was there before, so
/// it makes none.
fn made_rows(sql: &str, params: &[Value], result: &Value) -> Vec<(String, Map<String, Value>)> {
    let words = words(sql);
    if words.first().is_none_or(|w| w != "insert") || words.iter().any(|w| w == "update") {
        return Vec::new();
    }
    let mut made: Vec<_> = result_rows(result).collect();
    // A one-row insert also gives the columns of its parameters, so a
    // later read by one of them (an email) finds the row.
    if let [(_, columns)] = made.as_mut_slice() {
        let named = crate::redact::sql::param_names(System::Postgres, sql).into_iter();
        for (column, value) in named.filter_map(|(i, c)| Some((c, params.get(i)?))) {
            let entry = columns.entry(column.to_owned());
            entry.or_insert_with(|| seed_value(value));
        }
    }
    made
}

/// The SQL and parameters of a call of `system`, the calls that its seed part
/// reads. Every rule reads MySQL text in the Postgres form.
fn sql_of(call: &Call, system: System) -> Option<(Cow<'_, str>, &[Value])> {
    match call.statement().filter(|s| s.0 == system)? {
        (System::Mysql, sql, params) => Some((mysql::as_postgres(sql), params)),
        (System::Postgres, sql, params) => Some((sql.into(), params)),
        _ => None,
    }
}

/// The `ok` part of a result, with the origin of each column (`mysql::with_origins`).
fn ok_of<'a>(call: &Call, result: &'a Value) -> Cow<'a, Value> {
    let ok = result.get("ok").unwrap_or(&Value::Null);
    let mysql = call.statement().filter(|s| s.0 == System::Mysql);
    let borrowed = Cow::Borrowed(ok);
    mysql.map_or(borrowed, |(_, sql, _)| mysql::with_origins(sql, ok))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The tables that the columns of a result came from.
fn origin_tables(origins: &[Value]) -> BTreeSet<&str> {
    origins.iter().filter_map(|o| o["table"].as_str()).collect()
}

/// Each table row of each row of a database result.
fn result_rows(result: &Value) -> impl Iterator<Item = (String, Map<String, Value>)> + '_ {
    let origins = items(&result["origins"]);
    let rows = items(&result["rows"]).iter();
    rows.flat_map(|row| row_columns(origins, row))
}

/// The values of one result row by the table and column each came from, in the form Postgres reads.
fn row_columns<'a>(origins: &'a [Value], row: &Value) -> BTreeMap<String, Map<String, Value>> {
    let names = origins.iter().map(|o| o["name"].as_str().unwrap_or(""));
    let names: Vec<&str> = names.collect();
    let mut by_table: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let place = |(i, o): (usize, &'a Value)| Some((i, o["table"].as_str()?, o["column"].as_str()?));
    for (index, table, column) in origins.iter().enumerate().filter_map(place) {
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

/// A recorded value in the form Postgres reads from JSON. The Node.js SDK
/// tags dates, bytes, and big integers (decision 82). A rule masks the value
/// inside a tag (a birth date), and such a value is its mask (decision 325).
fn seed_value(value: &Value) -> Value {
    let tagged = value.as_object().filter(|tag| tag.len() == 1);
    let inner = tagged.and_then(|tag| tag.iter().find(|(name, _)| name.starts_with('$')));
    if let Some((_, mask)) = inner.filter(|(_, v)| v.as_str().is_some_and(is_masked)) {
        return mask.clone();
    }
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

/// The first word of a SQL text, or an empty string.
fn verb(sql: &str) -> String {
    words(sql).into_iter().next().unwrap_or_default()
}

/// True when a query can have left out rows of its table. ORMs add filters
/// that cut nothing (Prisma: `WHERE 1=1 ... OFFSET $1` with 0), so those do
/// not count, and neither does a `LIMIT` above the rows that came back.
fn is_filtered(words: &[String], params: &[Value], rows: usize) -> bool {
    let value = |at: usize| clause_value(words, params, at);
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

/// The number after the word at `at` (`LIMIT 5`, `OFFSET $2`), from the SQL
/// or the recorded parameters.
fn clause_value(words: &[String], params: &[Value], at: usize) -> Option<usize> {
    let word = words.get(at + 1)?;
    match word.strip_prefix('$') {
        Some(index) => {
            let param = params.get(index.parse::<usize>().ok()?.checked_sub(1)?)?;
            key_text(param)?.parse().ok()
        }
        None => word.parse().ok(),
    }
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
mod tests;
