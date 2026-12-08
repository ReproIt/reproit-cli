//! The schema of the seeded database, and the unique keys that identify a row.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::key_text;
use super::stand_in::ForeignKey;

/// The tables of the seeded database as one JSON array. The CLI runs it with
/// `psql` after the app's startup has created the schema.
pub const SCHEMA_QUERY: &str = "SELECT coalesce(json_agg(json_build_object( \
 'name', CASE WHEN n.nspname = 'public' THEN c.relname ELSE n.nspname || '.' || c.relname END, \
 'columns', (SELECT json_agg(json_build_object('name', a.attname, \
   'type', format_type(a.atttypid, a.atttypmod), 'not_null', a.attnotnull, \
   'has_default', a.atthasdef OR a.attidentity <> '', 'generated', a.attgenerated <> '', \
   'widen', CASE WHEN (a.atttypid IN (1042, 1043) AND a.atttypmod > 0 OR (SELECT t.typtype \
     FROM pg_type t WHERE t.oid = a.atttypid) = 'e') AND a.attinhcount = 0 \
     AND c.reloftype = 0 AND NOT EXISTS (SELECT FROM pg_depend d WHERE d.refobjid = c.oid \
     AND d.refobjsubid = a.attnum AND (d.classid IN ('pg_rewrite'::regclass, \
     'pg_policy'::regclass, 'pg_trigger'::regclass) OR (d.classid = 'pg_class'::regclass \
     AND d.objid = c.oid AND d.objsubid <> a.attnum))) THEN format('ALTER COLUMN %I TYPE %s', \
     a.attname, CASE a.atttypid WHEN 1042 THEN 'bpchar' WHEN 1043 THEN 'varchar' \
     ELSE 'text' END) END, \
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
   WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND s.seq IS NOT NULL), \
 'foreign_keys', (SELECT json_agg(json_build_object('name', k.conname, \
   'columns', (SELECT json_agg(a.attname ORDER BY array_position(k.conkey, a.attnum)) \
     FROM pg_attribute a WHERE a.attrelid = k.conrelid AND a.attnum = ANY(k.conkey)), \
   'references', (SELECT CASE WHEN rn.nspname = 'public' THEN r.relname \
     ELSE rn.nspname || '.' || r.relname END FROM pg_class r \
     JOIN pg_namespace rn ON rn.oid = r.relnamespace WHERE r.oid = k.confrelid), \
   'referenced', (SELECT json_agg(a.attname ORDER BY array_position(k.confkey, a.attnum)) \
     FROM pg_attribute a WHERE a.attrelid = k.confrelid AND a.attnum = ANY(k.confkey)), \
   'definition', pg_get_constraintdef(k.oid))) \
   FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'f'))), \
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
    /// The foreign keys of the table. Only Postgres gives them (decision 319).
    #[serde(default)]
    pub foreign_keys: Option<Vec<ForeignKey>>,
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
    /// The `ALTER TABLE` clause that lifts the length limit of a `CHAR(n)`
    /// or `VARCHAR(n)` column (decision 296), or makes an enum or a MySQL
    /// `SET` text (decision 297), so that a mask fits.
    #[serde(default)]
    pub widen: Option<String>,
}

/// The statements that widen the columns of `schema` where a mask does not fit.
pub(super) fn widened(schema: &Schema, ident: fn(&str) -> String) -> String {
    let mut sql = String::new();
    for (name, table) in &schema.tables {
        let clauses = table.columns.iter().filter_map(|c| c.widen.as_deref());
        let clauses: Vec<&str> = clauses.collect();
        if !clauses.is_empty() {
            let _ = writeln!(sql, "ALTER TABLE {} {};", ident(name), clauses.join(", "));
        }
    }
    sql
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Sequence {
    pub column: String,
    pub sequence: String,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub(super) tables: BTreeMap<String, Table>,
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
    pub(super) fn row_key(&self, table: &str, row: &Map<String, Value>) -> Option<Vec<String>> {
        let columns = self.tables.get(table)?.primary_key.as_deref()?;
        let key: Option<Vec<String>> = columns.iter().map(|c| key_text(row.get(c)?)).collect();
        key.filter(|key| !key.is_empty())
    }
}

/// The unique keys of a table, or its primary key when it lists none.
pub(super) fn unique_keys(table: &Table) -> Vec<&[String]> {
    match &table.unique_keys {
        Some(keys) if !keys.is_empty() => keys.iter().map(Vec::as_slice).collect(),
        _ => table.primary_key.as_deref().into_iter().collect(),
    }
}

/// True when two rows have the same value for every column of a unique key.
pub(super) fn same_key(table: &Table, a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    let equal = |c: &String| {
        let (a, b) = (a.get(c).and_then(key_text), b.get(c).and_then(key_text));
        a.is_some() && a == b
    };
    let mut keys = unique_keys(table).into_iter();
    keys.any(|key| !key.is_empty() && key.iter().all(equal))
}
