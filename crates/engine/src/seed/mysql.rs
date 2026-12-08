//! The MySQL seed part (decision 227): the shared seed rules read MySQL text
//! in the Postgres form, a result gets the origin of each column, and the
//! recorded rows become a MySQL script. Both MySQL drivers come here: `mysql2`
//! records `orgTable` and `orgName` with each column, and `sqlx` 0.8 keeps no
//! table, so a plain one-table `SELECT` names it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use super::stand_in::{self, Form};
use super::{Column, Plan, Recorded, Schema, Table, items};

/// The tables of the database of the session as one JSON array, in the form
/// of `Schema::parse`. A unique key with a functional part is left out.
pub const SCHEMA_QUERY: &str = "SELECT COALESCE(JSON_ARRAYAGG(JSON_OBJECT( \
 'name', t.TABLE_NAME, \
 'columns', (SELECT JSON_ARRAYAGG(JSON_OBJECT('name', c.COLUMN_NAME, 'type', c.COLUMN_TYPE, \
   'not_null', c.IS_NULLABLE = 'NO', \
   'has_default', c.COLUMN_DEFAULT IS NOT NULL OR c.EXTRA LIKE '%auto_increment%', \
   'generated', c.GENERATION_EXPRESSION <> '', \
   'widen', IF((c.DATA_TYPE IN ('char', 'varchar') AND c.CHARACTER_MAXIMUM_LENGTH < 128 \
     OR c.DATA_TYPE IN ('enum', 'set')) AND c.EXTRA = '', CONCAT('MODIFY `', \
     REPLACE(c.COLUMN_NAME, '`', '``'), '` ', IF(c.DATA_TYPE = 'char', 'char', 'varchar'), \
     '(', GREATEST(c.CHARACTER_MAXIMUM_LENGTH, 128), ') CHARACTER SET ', c.CHARACTER_SET_NAME, \
     ' COLLATE ', c.COLLATION_NAME, \
     IF(c.IS_NULLABLE = 'NO', ' NOT NULL', ' NULL'), \
     IF(c.COLUMN_DEFAULT IS NULL, '', CONCAT(' DEFAULT ', QUOTE(c.COLUMN_DEFAULT))), \
     ' COMMENT ', QUOTE(c.COLUMN_COMMENT)), NULL))) \
   FROM information_schema.COLUMNS c \
   WHERE c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME), \
 'primary_key', (SELECT JSON_ARRAYAGG(s.COLUMN_NAME) FROM information_schema.STATISTICS s \
   WHERE s.TABLE_SCHEMA = t.TABLE_SCHEMA AND s.TABLE_NAME = t.TABLE_NAME \
   AND s.INDEX_NAME = 'PRIMARY'), \
 'unique_keys', (SELECT JSON_ARRAYAGG(k.columns) FROM (SELECT JSON_ARRAYAGG(s.COLUMN_NAME) \
   AS columns FROM information_schema.STATISTICS s WHERE s.TABLE_SCHEMA = t.TABLE_SCHEMA \
   AND s.TABLE_NAME = t.TABLE_NAME AND s.NON_UNIQUE = 0 GROUP BY s.INDEX_NAME \
   HAVING COUNT(s.COLUMN_NAME) = COUNT(*)) k), \
 'sequences', (SELECT JSON_ARRAYAGG(JSON_OBJECT('column', c.COLUMN_NAME, 'sequence', t.TABLE_NAME)) \
   FROM information_schema.COLUMNS c WHERE c.TABLE_SCHEMA = t.TABLE_SCHEMA \
   AND c.TABLE_NAME = t.TABLE_NAME AND c.EXTRA LIKE '%auto_increment%'))), JSON_ARRAY()) \
 FROM information_schema.TABLES t \
 WHERE t.TABLE_SCHEMA = DATABASE() AND t.TABLE_TYPE = 'BASE TABLE';";

/// The column of the new ID of a MySQL insert, until the schema names the
/// `AUTO_INCREMENT` column (`name_insert_ids`).
const INSERT_ID: &str = "$insert_id";

/// The seed script runs with no foreign key checks, in UTC, and in strict
/// mode. An ID of 0 is a value, not a request for a new one.
const SESSION: &str = "SET SESSION FOREIGN_KEY_CHECKS = 0;\n\
SET SESSION sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION';\n\
SET SESSION time_zone = '+00:00';\nSTART TRANSACTION;\n";

/// SQL text that this reader reads. Longer text stays as it is.
const MAX_SQL_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    /// A name in backticks.
    Quoted(&'a str),
    /// A string literal, without its quotes.
    Text(&'a str),
    Param,
    Punct(char),
}

/// The tokens of a MySQL statement, or `None` for text that this reader
/// does not know: a comment, an identifier placeholder (`??`), or a string
/// with a backslash or with the other quote in it.
fn tokens(sql: &str) -> Option<Vec<Token<'_>>> {
    if sql.len() > MAX_SQL_BYTES {
        return None;
    }
    let mut tokens = Vec::new();
    let mut chars = sql.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let token = match c {
            _ if c.is_whitespace() => continue,
            '#' => return None,
            '-' if chars.peek().is_some_and(|(_, n)| *n == '-') => return None,
            '/' if chars.peek().is_some_and(|(_, n)| *n == '*') => return None,
            '\'' | '"' | '`' => {
                let end = sql[start + 1..].find(c)? + start + 1;
                while chars.next_if(|(at, _)| *at <= end).is_some() {}
                let inside = &sql[start + 1..end];
                // The Postgres form puts a string in single quotes and a name in
                // double quotes.
                let refused: &[char] = match c {
                    '\'' => &['\\'],
                    '"' => &['\\', '\''],
                    _ => &['"'],
                };
                if inside.contains(refused) {
                    return None;
                }
                if c == '`' {
                    Token::Quoted(inside)
                } else {
                    Token::Text(inside)
                }
            }
            '?' if chars.next_if(|(_, n)| *n == '?').is_some() => return None,
            '?' => Token::Param,
            _ if c.is_alphanumeric() || c == '_' || c == '$' => {
                let mut end = start + c.len_utf8();
                let word = |(_, n): &(usize, char)| n.is_alphanumeric() || matches!(n, '_' | '$');
                while let Some((at, n)) = chars.next_if(word) {
                    end = at + n.len_utf8();
                }
                Token::Word(&sql[start..end])
            }
            _ => Token::Punct(c),
        };
        tokens.push(token);
    }
    Some(tokens)
}

/// MySQL text in the Postgres form that every seed rule reads: `$1` for the
/// first `?`, a name in double quotes, a string in single quotes, and
/// `LIMIT a, b` as `LIMIT b OFFSET a`. Text that `tokens` cannot read stays
/// as it is, and its `?` binds nothing.
pub(super) fn as_postgres(sql: &str) -> Cow<'_, str> {
    let Some(tokens) = tokens(sql) else {
        return Cow::Borrowed(sql);
    };
    let (mut text, mut params) = (String::with_capacity(sql.len() + 8), 0);
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        let joined = matches!(token, Token::Punct('.')) || text.ends_with('.');
        if !text.is_empty() && !joined {
            text.push(' ');
        }
        match (token, &tokens[at + 1..]) {
            (Token::Word(w), [offset, Token::Punct(','), limit, ..])
                if w.eq_ignore_ascii_case("limit") =>
            {
                let mut part = |token| match token {
                    Token::Param => {
                        params += 1;
                        format!("${params}")
                    }
                    Token::Word(word) => word.to_owned(),
                    _ => "?".to_owned(),
                };
                let (offset, limit) = (part(*offset), part(*limit));
                let _ = write!(text, "limit {limit} offset {offset}");
                at += 3;
            }
            (Token::Word(word), _) => text.push_str(word),
            (Token::Quoted(name), _) => {
                let _ = write!(text, "\"{name}\"");
            }
            (Token::Text(inside), _) => {
                let _ = write!(text, "'{inside}'");
            }
            (Token::Param, _) => {
                params += 1;
                let _ = write!(text, "${params}");
            }
            (Token::Punct(c), _) => text.push(*c),
        }
        at += 1;
    }
    Cow::Owned(text)
}

/// A MySQL result with `origins`, the form that the shared rules read. The
/// origin of a column comes from `mysql2`'s `orgTable` and `orgName`, else
/// from the SQL text (`origins_of_sql`). An insert of one row gives its new
/// ID as a row, so seeded replay leaves the row to the replayed insert.
pub(super) fn with_origins<'a>(sql: &str, ok: &'a Value) -> Cow<'a, Value> {
    let fields = items(&ok["fields"]);
    let words = super::words(sql);
    let origins = if ok.get("origins").is_some() || ok["multiple"] == true {
        None
    } else if words.first().is_some_and(|w| w == "insert") {
        return inserted(&words, ok).map_or(Cow::Borrowed(ok), Cow::Owned);
    } else if fields.iter().any(|field| field.get("orgTable").is_some()) {
        fn name<'a>(field: &'a Value, key: &str) -> Option<&'a str> {
            field[key].as_str().filter(|n| !n.is_empty())
        }
        let origin = |field: &Value| {
            let (table, column) = (name(field, "orgTable"), name(field, "orgName"));
            json!({"name": field["name"], "table": table, "column": table.and(column)})
        };
        Some(fields.iter().map(origin).collect())
    } else {
        origins_of_sql(sql, fields)
    };
    let Some(origins) = origins else {
        return Cow::Borrowed(ok);
    };
    let mut ok = ok.clone();
    ok["origins"] = Value::Array(origins);
    Cow::Owned(ok)
}

/// The new ID of a one-row `INSERT INTO t`, as a row of `t`: `sqlx` gives
/// `last_insert_id`, and `mysql2` gives `insertId` in its result header.
fn inserted(words: &[String], ok: &Value) -> Option<Value> {
    let table = words.get(1).filter(|w| *w == "into").and(words.get(2))?;
    let table = table.rsplit('.').next().unwrap_or(table);
    let header = &ok["rows"];
    let id = ok["last_insert_id"]
        .as_u64()
        .or_else(|| header["insertId"].as_u64());
    let affected = ok["rows_affected"]
        .as_u64()
        .or_else(|| header["affectedRows"].as_u64());
    let id = id.filter(|id| *id > 0 && affected == Some(1))?;
    let origin = json!({"name": INSERT_ID, "table": table, "column": INSERT_ID});
    Some(json!({"rows": [{INSERT_ID: id}], "origins": [origin]}))
}

/// The origins of a one-table `SELECT` from its text. A column that the
/// list names plainly (`id`, `t.id`, `*`) comes from the table, and any other
/// is computed. A list with `*` and a computed column gives every column as
/// computed. Other statements give `None`, so their rows are not seeded.
fn origins_of_sql(sql: &str, fields: &[Value]) -> Option<Vec<Value>> {
    let tokens = tokens(sql)?;
    let word = |at: usize, name: &str| matches!(tokens.get(at), Some(Token::Word(w)) if w.eq_ignore_ascii_case(name));
    let selects = (0..tokens.len()).filter(|&at| word(at, "select")).count();
    (word(0, "select") && selects == 1).then_some(())?;
    let from = (0..tokens.len()).find(|&at| word(at, "from"))?;
    let table = one_table(&tokens[from + 1..])?;
    let first = if word(1, "distinct") { 2 } else { 1 };
    let list = tokens[first..from].split(|t| *t == Token::Punct(','));
    let columns: Vec<Option<&str>> = list.map(plain_column).collect();
    let stars = columns.iter().filter(|c| **c == Some("*")).count();
    let origin = |name: &Value, column: Option<&str>| match column {
        Some("*") => json!({"name": name, "table": table, "column": name}),
        Some(column) => json!({"name": name, "table": table, "column": column}),
        None => json!({"name": name, "table": null, "column": null}),
    };
    let names = fields.iter().map(|field| &field["name"]);
    if stars == 0 && columns.len() == fields.len() {
        return Some(
            names
                .zip(columns)
                .map(|(name, c)| origin(name, c))
                .collect(),
        );
    }
    let computed = stars == 0 || columns.contains(&None);
    Some(
        names
            .map(|name| origin(name, (!computed).then_some("*")))
            .collect(),
    )
}

/// The column of an item of a select list that names one plainly, or `*`.
fn plain_column<'a>(item: &[Token<'a>]) -> Option<&'a str> {
    let name = |token: &Token<'a>| match token {
        Token::Word(word) if !is_literal(word) => Some(*word),
        Token::Quoted(name) => Some(*name),
        Token::Punct('*') => Some("*"),
        _ => None,
    };
    match item {
        [column] | [_, Token::Punct('.'), column] => name(column),
        _ => None,
    }
}

/// A word that is a value, not a column: a number, `NULL`, or a boolean.
fn is_literal(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    word.starts_with(|c: char| c.is_ascii_digit()) || matches!(&*lower, "null" | "true" | "false")
}

/// The table of a `FROM` with one table of the session's database, with an
/// optional alias. A join, a subquery, or a name with a database gives `None`.
fn one_table<'a>(after_from: &[Token<'a>]) -> Option<&'a str> {
    const ENDS: &[&str] = &[
        "where", "group", "having", "order", "limit", "for", "lock", "window",
    ];
    let end = after_from.iter().position(|token| {
        matches!(token, Token::Word(w) if ENDS.iter().any(|e| w.eq_ignore_ascii_case(e)))
            || *token == Token::Punct(';')
    });
    let names: Vec<&str> = (after_from[..end.unwrap_or(after_from.len())].iter())
        .map(|token| match token {
            Token::Word(word) => Some(*word),
            Token::Quoted(name) => Some(*name),
            _ => None,
        })
        .collect::<Option<_>>()?;
    match names.as_slice() {
        [table] | [table, _] => Some(table),
        [table, keyword, _] if keyword.eq_ignore_ascii_case("as") => Some(table),
        _ => None,
    }
}

/// `recorded` with the new ID of each MySQL insert under the name of the
/// `AUTO_INCREMENT` column of its table, or `None` when no insert gave one.
/// A table with no such column takes no ID.
pub(super) fn name_insert_ids(recorded: &Recorded, schema: &Schema) -> Option<Recorded> {
    if !recorded
        .created
        .iter()
        .any(|(_, row)| row.contains_key(INSERT_ID))
    {
        return None;
    }
    let mut named = recorded.clone();
    for (table, row) in &mut named.created {
        name_insert_id(schema, table, row);
    }
    Some(named)
}

/// `row` with its new ID under the name of the `AUTO_INCREMENT` column of
/// `table`. A table with no such column takes no ID.
pub(super) fn name_insert_id(schema: &Schema, table: &str, row: &mut Map<String, Value>) {
    let id = row.remove(INSERT_ID);
    let sequences = schema
        .tables
        .get(table)
        .and_then(|t| t.sequences.as_deref());
    if let (Some(id), Some([sequence, ..])) = (id, sequences) {
        row.entry(sequence.column.clone()).or_insert(id);
    }
}

/// The script that writes the seeded rows in one transaction. Then each
/// `AUTO_INCREMENT` gives the first ID that the capture inserted, else the
/// ID after the seeded ones. `InnoDB` never sets it below an ID in the table.
pub(super) fn with_script(mut plan: Plan, schema: &Schema, created: &[Created]) -> Plan {
    match script(schema, &plan.seeded, created) {
        Ok(sql) => plan.sql = sql,
        Err(reason) => plan.incomplete = Some(reason),
    }
    plan
}

type Created = (String, Map<String, Value>);

fn script(
    schema: &Schema,
    seeded: &BTreeMap<String, BTreeMap<Vec<String>, Map<String, Value>>>,
    created: &[Created],
) -> Result<String, String> {
    // `ALTER TABLE` commits, so it runs before the transaction.
    let widened = super::schema::widened(schema, ident) + "START TRANSACTION;";
    let mut sql = SESSION.replace("START TRANSACTION;", &widened);
    let stand_ins = stand_in::unread(schema, seeded, form);
    for (table, rows) in seeded {
        for (key, row) in rows {
            let filled = stand_ins.get(table).and_then(|rows| rows.get(key));
            sql.push_str(&insert(
                &schema.tables[table],
                row,
                filled.unwrap_or(&Map::new()),
            )?);
        }
    }
    sql.push_str("COMMIT;\n");
    // `mysql2` gives a BIGINT as a string.
    let number = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    for (table, definition) in &schema.tables {
        for sequence in definition.sequences.as_deref().unwrap_or_default() {
            let id = |row: &Map<String, Value>| number(row.get(&sequence.column)?);
            let made = created.iter().filter(|(t, _)| t == table);
            let first = made.filter_map(|(_, row)| id(row)).min();
            let rows = seeded.get(table).into_iter().flat_map(BTreeMap::values);
            let next = first.or_else(|| Some(rows.filter_map(id).max()? + 1));
            if let Some(next) = next.filter(|next| *next > 0) {
                let _ = writeln!(sql, "ALTER TABLE {} AUTO_INCREMENT = {next};", ident(table));
            }
        }
    }
    Ok(sql)
}

/// The upsert of one seeded row: recorded columns, then for each `NOT NULL`
/// column with no default that no read returned, its stand-in in `filled`
/// (decision 319) or a typed zero. Neither replaces a value that the
/// startup wrote.
fn insert(
    table: &Table,
    recorded: &Map<String, Value>,
    filled: &Map<String, Value>,
) -> Result<String, String> {
    let (mut names, mut values, mut updates) = (Vec::new(), Vec::new(), Vec::new());
    let key = table.primary_key.as_deref().unwrap_or_default();
    for column in table.columns.iter().filter(|c| !c.generated) {
        let value = match recorded.get(&column.name) {
            Some(value) => literal(column, value),
            None if column.not_null && !column.has_default => (filled.get(&column.name))
                .map(|value| literal(column, value))
                .or_else(|| zero(column))
                .ok_or_else(|| {
                    format!(
                        "column {}.{} of type {} was never read and has no default or zero value",
                        table.name, column.name, column.type_name
                    )
                })?,
            None => continue,
        };
        let name = ident(&column.name);
        if recorded.contains_key(&column.name) && !key.contains(&column.name) {
            updates.push(format!("{name} = reproit_row.{name}"));
        }
        names.push(name);
        values.push(value);
    }
    // A row that is there already and gets no recorded value stays as it is.
    // The name has its table, because MySQL refuses a bare name that the row
    // alias also holds as ambiguous.
    if updates.is_empty() {
        let first = names.first().cloned().unwrap_or_default();
        let first = format!("{}.{first}", ident(&table.name));
        updates.push(format!("{first} = {first}"));
    }
    Ok(format!(
        "INSERT INTO {} ({}) VALUES ({}) AS reproit_row ON DUPLICATE KEY UPDATE {};\n",
        ident(&table.name),
        names.join(", "),
        values.join(", "),
        updates.join(", ")
    ))
}

/// A recorded value as a MySQL literal for `column`. Bytes are `\x` hex text
/// (`seed_value`), and a time from Node.js is RFC 3339 in UTC.
fn literal(column: &Column, value: &Value) -> String {
    let kind = column.type_name.as_str();
    let text = match value {
        Value::Null => return "NULL".to_owned(),
        Value::Bool(flag) => return u8::from(*flag).to_string(),
        Value::Number(number) => return number.to_string(),
        Value::String(text) => text.as_str(),
        other => return quote(&other.to_string()),
    };
    let hex = text
        .strip_prefix("\\x")
        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    let time = ["date", "timestamp"].iter().any(|p| kind.starts_with(p));
    match hex {
        Some(hex) if is_bytes(kind) => format!("X'{hex}'"),
        _ if time && text.len() >= 20 && text.as_bytes()[10] == b'T' && text.ends_with('Z') => {
            let time = text[..text.len() - 1].replacen('T', " ", 1);
            quote(if kind == "date" { &time[..10] } else { &time })
        }
        _ => quote(text),
    }
}

/// A type whose recorded values are bytes.
fn is_bytes(kind: &str) -> bool {
    [
        "binary",
        "varbinary",
        "tinyblob",
        "blob",
        "mediumblob",
        "longblob",
        "bit(",
    ]
    .iter()
    .any(|prefix| kind.starts_with(prefix))
}

/// The typed zero of a column type, or `None` for a type with no obvious one.
fn zero(column: &Column) -> Option<String> {
    let kind = column.type_name.as_str();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    let numbers = [
        "tinyint",
        "smallint",
        "mediumint",
        "int",
        "bigint",
        "decimal",
        "float",
        "double",
        "year",
        "bit",
    ];
    let texts = [
        "char",
        "varchar",
        "tinytext",
        "text",
        "mediumtext",
        "longtext",
        "set(",
    ];
    Some(match kind {
        _ if kind.starts_with("enum('") => quote(&first_label(&kind[6..])),
        _ if starts(&numbers) => "0".to_owned(),
        _ if starts(&texts) => "''".to_owned(),
        _ if is_bytes(kind) => "X''".to_owned(),
        "date" => "'1970-01-01'".to_owned(),
        _ if starts(&["datetime", "timestamp"]) => "'1970-01-01 00:00:01'".to_owned(),
        _ if starts(&["time"]) => "'00:00:00'".to_owned(),
        "json" => "'{}'".to_owned(),
        _ => return None,
    })
}

/// The stand-in form of a MySQL type, as `COLUMN_TYPE` gives it (decision 319).
fn form(kind: &str) -> Form {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| kind.starts_with(p));
    let number = |signed: u64| {
        Form::Number(if kind.contains("unsigned") {
            signed * 2 + 1
        } else {
            signed
        })
    };
    match kind {
        _ if starts(&[
            "char",
            "varchar",
            "tinytext",
            "text",
            "mediumtext",
            "longtext",
        ]) =>
        {
            Form::Text
        }
        _ if starts(&["tinyint"]) => number(127),
        _ if starts(&["smallint"]) => number(32_767),
        _ if starts(&["mediumint"]) => number(8_388_607),
        _ if starts(&["int"]) => number(2_147_483_647),
        _ if starts(&["decimal"]) => Form::Number(stand_in::decimal_max(kind)),
        _ if starts(&["bigint", "float", "double"]) => Form::Number(stand_in::SAFE_INTEGER),
        "date" => Form::Date,
        _ if starts(&["datetime", "timestamp"]) => Form::Timestamp,
        _ if starts(&["varbinary", "blob", "tinyblob", "mediumblob", "longblob"]) => Form::Bytes,
        _ => Form::Fixed,
    }
}

/// The first label of an `enum('a','b')` type, from after its first quote.
/// A doubled quote is one quote.
fn first_label(after_quote: &str) -> String {
    let mut label = String::new();
    let mut chars = after_quote.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if chars.next_if_eq(&'\'').is_some() => label.push('\''),
            '\'' => break,
            _ => label.push(c),
        }
    }
    label
}

fn ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// A string literal. The seed session's SQL mode reads a backslash as an
/// escape, so a backslash is doubled.
fn quote(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('\'', "''")
        .replace('\0', "\\0");
    format!("'{escaped}'")
}

#[cfg(test)]
mod tests;
