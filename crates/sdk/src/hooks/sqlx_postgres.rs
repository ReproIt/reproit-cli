//! Postgres through `sqlx`. Replaces `sqlx::PgPool`, `sqlx::query`,
//! `sqlx::query_as`, `sqlx::query_scalar`, and `sqlx::raw_sql`. Names, paths,
//! and row types are those of `sqlx`, so `reproit init` only changes paths.
//! Rows are `sqlx::postgres::PgRow` and decode with `sqlx::FromRow`, tuples,
//! and `Row::get`, so app code that compiles against `sqlx` compiles here
//! with no change (trial 15).
//!
//! Each query records its SQL, its parameters, its rows as JSON, the name
//! and type OID of each column (`fields`, as the TypeScript SDK records
//! them), and the types of one database that they reach (`types`). In record
//! mode the app gets the live rows. In replay no database is opened: `replay`
//! gives the recorded rows to `sqlx` over a socket in the app, so they are
//! `PgRow`s that decode the same way. In a seeded replay the pool goes to
//! the seeded Postgres, and each query runs live.
//!
//! A result also gets the origin of each column (`origins`) and the server
//! version (`server_version_num`), so seeded replay can put the recorded rows
//! back into the right tables.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reproit_record::{Call, System};
use reproit_wire_postgres::types::PgTypes;
use reproit_wire_postgres::value as pg_value;
use serde_json::{Value, json};
use sqlx::Column;
pub use sqlx::Postgres;
pub use sqlx::postgres::PgRow;
use sqlx::postgres::{PgColumn, PgConnectOptions};
pub use sqlx::{FromRow, Row};

use crate::mode::{self, HookError, Seeded};

mod replay;
mod types;

use types::Describe as _;

/// A Postgres pool. In replay it has no connection.
#[derive(Clone, Debug)]
pub struct PgPool {
    inner: Option<sqlx::PgPool>,
}

/// A database error with its SQLSTATE code. The same in record and replay.
#[derive(Clone, Debug, thiserror::Error)]
#[error("database error{}: {message}", code.as_ref().map(|c| format!(" {c}")).unwrap_or_default())]
pub struct Error {
    code: Option<String>,
    message: String,
}

impl Error {
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub fn is_unique_violation(&self) -> bool {
        self.code() == Some("23505")
    }

    fn from_hook(error: HookError) -> Error {
        match error {
            HookError::Failed(value) => Error {
                code: value["code"].as_str().map(str::to_owned),
                message: value["message"]
                    .as_str()
                    .unwrap_or("query failed")
                    .to_owned(),
            },
            HookError::Diverged(reason) => {
                Error::without_code(format!("reproit replay diverged: {reason}"))
            }
        }
    }

    fn without_code(message: String) -> Error {
        Error {
            code: None,
            message,
        }
    }
}

fn error_json(error: &sqlx::Error) -> Value {
    let code = error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map(std::borrow::Cow::into_owned);
    json!({ "code": code, "message": error.to_string() })
}

/// The `sqlx::postgres` names.
pub mod postgres {
    pub use super::{PgArguments, PgPool, PgPoolOptions, PgQueryResult};
    pub use sqlx::postgres::PgRow;
}

impl PgPool {
    pub async fn connect(url: &str) -> Result<PgPool, Error> {
        PgPoolOptions::new().connect(url).await
    }
}

/// Pool settings, like `sqlx::postgres::PgPoolOptions`.
#[derive(Clone, Debug, Default)]
pub struct PgPoolOptions(sqlx::postgres::PgPoolOptions);

impl PgPoolOptions {
    pub fn new() -> PgPoolOptions {
        PgPoolOptions(sqlx::postgres::PgPoolOptions::new())
    }

    #[must_use]
    pub fn max_connections(self, max: u32) -> PgPoolOptions {
        PgPoolOptions(self.0.max_connections(max))
    }

    #[must_use]
    pub fn min_connections(self, min: u32) -> PgPoolOptions {
        PgPoolOptions(self.0.min_connections(min))
    }

    #[must_use]
    pub fn acquire_timeout(self, timeout: Duration) -> PgPoolOptions {
        PgPoolOptions(self.0.acquire_timeout(timeout))
    }

    pub async fn connect(self, url: &str) -> Result<PgPool, Error> {
        let options = self.0;
        let call = || Call::Database {
            system: System::Postgres,
            sql: "CONNECT".into(),
            params: Vec::new(),
        };
        let mut pool = None;
        let live = || async {
            // In a seeded replay the app's URL is a mask: the pool goes to the
            // seeded server whatever it says.
            let connected = match mode::seeded() {
                Some(seeded) => options.connect_with(seeded_options(seeded)).await,
                None => options.connect(url).await,
            };
            pool = Some(connected.map_err(|e| error_json(&e))?);
            Ok(json!({ "connected": true }))
        };
        mode::effect(call, live).await.map_err(Error::from_hook)?;
        Ok(PgPool { inner: pool })
    }
}

/// `postgres://reproit@localhost:5432/<database>?host=<dir>`, built from
/// parts so a path with spaces needs no escaping.
fn seeded_options(seeded: &Seeded) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass()
        .socket(&seeded.postgres_dir)
        .port(5432)
        .username("reproit")
        .database(&seeded.database)
}

/// A query parameter. Its JSON form enters the call key.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Timestamp(DateTime<Utc>),
    Uuid(uuid::Uuid),
    Json(Value),
}

impl Param {
    fn to_json(&self) -> Value {
        match self {
            Param::Null => Value::Null,
            Param::Bool(value) => json!(value),
            Param::Int(value) => json!(value),
            Param::Float(value) => json!(value),
            Param::Text(value) => json!(value),
            Param::Timestamp(value) => json!({ "timestamptz": value.to_rfc3339() }),
            Param::Uuid(value) => json!({ "uuid": value.to_string() }),
            Param::Json(value) => json!({ "json": value }),
        }
    }

    fn bind(
        self,
        query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
        match self {
            Param::Null => query.bind(None::<String>),
            Param::Bool(value) => query.bind(value),
            Param::Int(value) => query.bind(value),
            Param::Float(value) => query.bind(value),
            Param::Text(value) => query.bind(value),
            Param::Timestamp(value) => query.bind(value),
            Param::Uuid(value) => query.bind(value),
            Param::Json(value) => query.bind(sqlx::types::Json(value)),
        }
    }
}

macro_rules! param_from {
    ($($source:ty => $variant:ident),* $(,)?) => {
        $(impl From<$source> for Param {
            fn from(value: $source) -> Param {
                Param::$variant(value.into())
            }
        })*
    };
}

param_from!(bool => Bool, i64 => Int, i32 => Int, i16 => Int, f64 => Float, String => Text,
    &str => Text, &String => Text, DateTime<Utc> => Timestamp, uuid::Uuid => Uuid, Value => Json);

impl<T: Into<Param>> From<Option<T>> for Param {
    fn from(value: Option<T>) -> Param {
        value.map_or(Param::Null, Into::into)
    }
}

/// One SQL statement with parameters. Its rows are `PgRow`s.
pub struct Query {
    sql: String,
    params: Vec<Param>,
    raw: bool,
}

pub fn query(sql: &str) -> Query {
    Query {
        sql: sql.to_owned(),
        params: Vec::new(),
        raw: false,
    }
}

/// Several statements without parameters, for migrations.
pub fn raw_sql(sql: &str) -> Query {
    Query {
        raw: true,
        ..query(sql)
    }
}

/// A statement whose rows decode into `O` with `sqlx::FromRow`, as in
/// `sqlx::query_as`: a tuple or a `#[derive(FromRow)]` struct. `DB` is always
/// `Postgres`, as in `query_as::<_, O>`.
pub fn query_as<DB, O>(sql: &str) -> QueryAs<DB, O> {
    QueryAs {
        query: query(sql),
        row: PhantomData,
    }
}

pub struct QueryAs<DB, O> {
    query: Query,
    row: PhantomData<fn() -> (DB, O)>,
}

/// A statement whose rows give the first column as `O`, as in
/// `sqlx::query_scalar`.
pub fn query_scalar<DB, O>(sql: &str) -> QueryScalar<DB, O> {
    QueryScalar(query_as(sql))
}

pub struct QueryScalar<DB, O>(QueryAs<DB, (O,)>);

/// Arguments for `query_with`, like `sqlx::postgres::PgArguments`. That type
/// is opaque binary, so this one keeps the values to record them as params.
#[derive(Clone, Debug, Default)]
pub struct PgArguments(Vec<Param>);

impl PgArguments {
    /// As `sqlx::Arguments::add`. It never fails, but keeps the `Result`, so
    /// app code that unwraps it compiles unchanged.
    pub fn add(&mut self, value: impl Into<Param>) -> Result<(), sqlx::error::BoxDynError> {
        self.0.push(value.into());
        Ok(())
    }
}

/// As `sqlx::query_with`. `PgArguments` is the one argument type, so `DB` is
/// not a parameter here: nothing would infer it.
pub fn query_with<A: Into<PgArguments>>(sql: &str, arguments: A) -> Query {
    let params = arguments.into().0;
    Query {
        params,
        ..query(sql)
    }
}

pub fn query_as_with<DB, O, A: Into<PgArguments>>(sql: &str, arguments: A) -> QueryAs<DB, O> {
    QueryAs {
        query: query_with(sql, arguments),
        row: PhantomData,
    }
}

pub fn query_scalar_with<DB, O, A>(sql: &str, arguments: A) -> QueryScalar<DB, O>
where
    A: Into<PgArguments>,
{
    QueryScalar(query_as_with(sql, arguments))
}

/// The result of `execute`.
#[derive(Clone, Copy, Debug)]
pub struct PgQueryResult {
    rows_affected: u64,
}

impl PgQueryResult {
    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }
}

/// What a query gave the app: the live rows, or in replay the recorded result.
enum Fetched {
    Live {
        rows: Vec<PgRow>,
        rows_affected: u64,
    },
    Recorded(Value),
}

impl Query {
    #[must_use]
    pub fn bind(mut self, value: impl Into<Param>) -> Query {
        self.params.push(value.into());
        self
    }

    pub async fn execute(self, pool: &PgPool) -> Result<PgQueryResult, Error> {
        let rows_affected = match self.run(pool, false).await? {
            Fetched::Live { rows_affected, .. } => rows_affected,
            Fetched::Recorded(result) => result["rows_affected"].as_u64().unwrap_or_default(),
        };
        Ok(PgQueryResult { rows_affected })
    }

    pub async fn fetch_all(self, pool: &PgPool) -> Result<Vec<PgRow>, Error> {
        match self.run(pool, true).await? {
            Fetched::Live { rows, .. } => Ok(rows),
            Fetched::Recorded(result) => {
                // The replay socket is in the replay directory, the one place
                // where the sandbox allows a socket.
                let socket = mode::replay_socket().map(|(socket, _)| socket);
                let dir = socket
                    .as_deref()
                    .and_then(Path::parent)
                    .ok_or_else(|| Error::without_code("replay rows: no replay socket".into()))?;
                replay::rows(&result, dir)
                    .await
                    .map_err(Error::without_code)
            }
        }
    }

    pub async fn fetch_optional(self, pool: &PgPool) -> Result<Option<PgRow>, Error> {
        Ok(self.fetch_all(pool).await?.into_iter().next())
    }

    pub async fn fetch_one(self, pool: &PgPool) -> Result<PgRow, Error> {
        one(self.fetch_all(pool).await?)
    }

    async fn run(self, pool: &PgPool, want_rows: bool) -> Result<Fetched, Error> {
        let call = || Call::Database {
            system: System::Postgres,
            sql: self.sql.clone(),
            params: self.params.iter().map(Param::to_json).collect(),
        };
        let live = || async {
            let Some(inner) = &pool.inner else {
                return Err(json!({ "code": null, "message": "pool has no connection" }));
            };
            let (rows, rows_affected) = if self.raw {
                let done = sqlx::raw_sql(&self.sql).execute(inner).await;
                (
                    Vec::new(),
                    done.map_err(|e| error_json(&e))?.rows_affected(),
                )
            } else {
                let mut query = sqlx::query(&self.sql);
                for param in self.params.iter().cloned() {
                    query = param.bind(query);
                }
                if want_rows {
                    let rows = query.fetch_all(inner).await.map_err(|e| error_json(&e))?;
                    let count = rows.len() as u64;
                    (rows, count)
                } else {
                    let done = query.execute(inner).await.map_err(|e| error_json(&e))?;
                    (Vec::new(), done.rows_affected())
                }
            };
            // sqlx gives the row description only with a row, so a result
            // with no rows has no fields or origins to name.
            let columns = rows.first().map_or(&[][..], Row::columns);
            let (json_rows, catalog) = rows_json(inner, &rows).await;
            let mut result = json!({ "rows": json_rows, "rows_affected": rows_affected });
            if !columns.is_empty() {
                result["fields"] = columns.iter().map(field_json).collect();
            }
            if let Some(types) = catalog.to_json() {
                result["types"] = types;
            }
            add_origins(inner, columns, &mut result).await;
            Ok((
                result,
                Fetched::Live {
                    rows,
                    rows_affected,
                },
            ))
        };
        mode::effect_with(call, live, Fetched::Recorded)
            .await
            .map_err(Error::from_hook)
    }
}

/// `{name, dataTypeID}`, the form of the TypeScript SDK. Replay needs the
/// type OID to give each value to `sqlx` with its recorded type.
fn field_json(column: &PgColumn) -> Value {
    let oid = column.type_info().oid().map(|oid| oid.0);
    json!({ "name": column.name(), "dataTypeID": oid })
}

/// The rows as JSON objects, and the types of one database that they hold.
/// A value that the codec cannot record is null, and the capture is marked
/// incomplete with the reason: an SDK fault never changes what the app
/// gets, which is the live rows.
async fn rows_json(pool: &sqlx::PgPool, rows: &[PgRow]) -> (Vec<Value>, PgTypes) {
    let mut catalog = PgTypes::default();
    let columns = rows.first().map_or(&[][..], Row::columns);
    let mut failed = None;
    for column in columns {
        if let Err(reason) = catalog.add(column.type_info(), 0) {
            failed.get_or_insert(format!("column {}: {reason}", column.name()));
        }
    }
    // Postgres 14 added multiranges.
    if !columns.is_empty()
        && CATALOG.version(pool).await >= Some(140_000)
        && let Err(reason) = catalog.add_ranges(pool).await
    {
        failed.get_or_insert(reason);
    }
    let json = rows.iter().map(|row| {
        let object = row.columns().iter().map(|column| {
            let raw = row.try_get_raw(column.ordinal()).map_err(|e| e.to_string());
            let oid = column.type_info().oid().map_or(0, |oid| oid.0);
            // Rows of a prepared statement are in the binary format. A NULL
            // has no bytes.
            let value = raw.and_then(|raw| match raw.as_bytes() {
                Err(_) => Ok(Value::Null),
                Ok(bytes) => pg_value::to_json(oid, &catalog, bytes),
            });
            let value = value.unwrap_or_else(|reason| {
                failed.get_or_insert_with(|| format!("column {}: {reason}", column.name()));
                Value::Null
            });
            (column.name().to_owned(), value)
        });
        Value::Object(object.collect())
    });
    let json = json.collect();
    if let Some(reason) = failed {
        mode::mark_incomplete(&format!("a database value is not recorded: {reason}"));
    }
    (json, catalog)
}

impl<DB, O> QueryAs<DB, O> {
    #[must_use]
    pub fn bind(mut self, value: impl Into<Param>) -> QueryAs<DB, O> {
        self.query = self.query.bind(value);
        self
    }
}

impl<O: for<'r> FromRow<'r, PgRow>> QueryAs<Postgres, O> {
    pub async fn fetch_all(self, pool: &PgPool) -> Result<Vec<O>, Error> {
        let rows = self.query.fetch_all(pool).await?;
        rows.iter().map(decode).collect()
    }

    pub async fn fetch_optional(self, pool: &PgPool) -> Result<Option<O>, Error> {
        let row = self.query.fetch_optional(pool).await?;
        row.as_ref().map(decode).transpose()
    }

    pub async fn fetch_one(self, pool: &PgPool) -> Result<O, Error> {
        decode(&self.query.fetch_one(pool).await?)
    }
}

impl<DB, O> QueryScalar<DB, O> {
    #[must_use]
    pub fn bind(self, value: impl Into<Param>) -> QueryScalar<DB, O> {
        QueryScalar(self.0.bind(value))
    }
}

impl<O> QueryScalar<Postgres, O>
where
    (O,): for<'r> FromRow<'r, PgRow>,
{
    pub async fn fetch_all(self, pool: &PgPool) -> Result<Vec<O>, Error> {
        let rows = self.0.fetch_all(pool).await?;
        Ok(rows.into_iter().map(|(value,)| value).collect())
    }

    pub async fn fetch_optional(self, pool: &PgPool) -> Result<Option<O>, Error> {
        Ok(self.0.fetch_optional(pool).await?.map(|(value,)| value))
    }

    pub async fn fetch_one(self, pool: &PgPool) -> Result<O, Error> {
        Ok(self.0.fetch_one(pool).await?.0)
    }
}

fn one<T>(rows: Vec<T>) -> Result<T, Error> {
    rows.into_iter()
        .next()
        .ok_or_else(|| Error::without_code("no rows returned".into()))
}

fn decode<O: for<'r> FromRow<'r, PgRow>>(row: &PgRow) -> Result<O, Error> {
    O::from_row(row).map_err(|error| Error::without_code(error.to_string()))
}

/// Adds `server_version_num` and `origins` to a live result. Off mode skips
/// it. When the catalog cannot be read, the key is left out, so the result
/// reads like one from before origins, and the app never sees the error.
async fn add_origins(pool: &sqlx::PgPool, columns: &[PgColumn], result: &mut Value) {
    if mode::mode() == mode::Mode::Off {
        return;
    }
    let version = CATALOG.version(pool).await;
    let origins = CATALOG.origins(pool, columns).await;
    if let Value::Object(object) = result {
        if let Some(version) = version {
            object.insert("server_version_num".into(), json!(version));
        }
        if let Some(origins) = origins {
            object.insert("origins".into(), Value::Array(origins));
        }
    }
}

/// The tables a process has seen, by OID. When full it starts again.
const TABLES_CACHED: usize = 1_024;

const CATALOG_SQL: &str = "SELECT c.oid::int8, n.nspname::text, c.relname::text, a.attnum, \
    a.attname::text FROM pg_catalog.pg_class c \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
    WHERE c.oid = ANY($1::int8[]::oid[]) AND a.attnum > 0 AND NOT a.attisdropped";

/// Table and column names by OID and column number, read live with one
/// catalog query for each new table. This is driver work: it uses the pool
/// directly, so it is never recorded or replayed.
#[derive(Default)]
struct Catalog {
    tables: Mutex<HashMap<u32, Table>>,
    version: OnceLock<i64>,
}

#[derive(Debug, Default)]
struct Table {
    /// `table`, or `schema.table` outside `public`.
    name: String,
    columns: HashMap<i16, String>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(Catalog::default);

/// One result column: its name, and its table OID and column number when it
/// comes straight from a table.
type ColumnSource<'a> = (&'a str, Option<u32>, Option<i16>);

impl Catalog {
    async fn version(&self, pool: &sqlx::PgPool) -> Option<i64> {
        if let Some(version) = self.version.get() {
            return Some(*version);
        }
        let sql = "SELECT current_setting('server_version_num')::int8";
        let version: i64 = sqlx::query_scalar(sql).fetch_one(pool).await.ok()?;
        Some(*self.version.get_or_init(|| version))
    }

    async fn origins(&self, pool: &sqlx::PgPool, columns: &[PgColumn]) -> Option<Vec<Value>> {
        let sources: Vec<ColumnSource<'_>> = columns
            .iter()
            .map(|c| {
                (
                    c.name(),
                    c.relation_id().map(|oid| oid.0),
                    c.relation_attribute_no(),
                )
            })
            .collect();
        let missing: Vec<i64> = {
            let tables = self.tables.lock().ok()?;
            let mut missing: Vec<i64> = sources
                .iter()
                .filter_map(|(_, oid, _)| oid.filter(|oid| *oid != 0 && !tables.contains_key(oid)))
                .map(i64::from)
                .collect();
            missing.sort_unstable();
            missing.dedup();
            missing
        };
        if !missing.is_empty() {
            let rows: Vec<(i64, String, String, i16, String)> = sqlx::query_as(CATALOG_SQL)
                .bind(missing)
                .fetch_all(pool)
                .await
                .ok()?;
            self.insert(rows);
        }
        origins_of(&sources, &*self.tables.lock().ok()?)
    }

    fn insert(&self, rows: Vec<(i64, String, String, i16, String)>) {
        let mut loaded: HashMap<u32, Table> = HashMap::new();
        for (oid, schema, table, number, column) in rows {
            let Ok(oid) = u32::try_from(oid) else {
                continue;
            };
            let entry = loaded.entry(oid).or_insert_with(|| Table {
                name: table_name(&schema, &table),
                columns: HashMap::new(),
            });
            entry.columns.insert(number, column);
        }
        if let Ok(mut tables) = self.tables.lock() {
            if tables.len() + loaded.len() > TABLES_CACHED {
                tables.clear();
            }
            tables.extend(loaded);
        }
    }
}

fn table_name(schema: &str, table: &str) -> String {
    if schema == "public" {
        table.to_owned()
    } else {
        format!("{schema}.{table}")
    }
}

/// One `{name, table, column}` per column, in column order. A computed column
/// has a null table and column. `None` when a table is not in the catalog
/// (dropped since), because a wrong origin would seed the wrong table.
fn origins_of(sources: &[ColumnSource<'_>], tables: &HashMap<u32, Table>) -> Option<Vec<Value>> {
    sources
        .iter()
        .map(|&(name, oid, number)| {
            let origin = (oid.filter(|oid| *oid != 0), number.filter(|n| *n > 0));
            let (Some(oid), Some(number)) = origin else {
                return Some(json!({ "name": name, "table": null, "column": null }));
            };
            let table = tables.get(&oid)?;
            let column = table.columns.get(&number)?;
            Some(json!({ "name": name, "table": table.name, "column": column }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_row(oid: i64, schema: &str, table: &str, number: i16, column: &str) -> CatalogRow {
        (oid, schema.into(), table.into(), number, column.into())
    }

    type CatalogRow = (i64, String, String, i16, String);

    fn catalog() -> Catalog {
        let catalog = Catalog::default();
        catalog.insert(vec![
            catalog_row(16_384, "public", "todos", 1, "id"),
            catalog_row(16_384, "public", "todos", 2, "title"),
            catalog_row(16_390, "public", "owners", 1, "id"),
            catalog_row(16_390, "public", "owners", 3, "name"),
            catalog_row(16_400, "audit", "events", 2, "note"),
        ]);
        catalog
    }

    #[test]
    fn origins_follow_column_order_and_name_schemas() {
        let catalog = catalog();
        let tables = catalog.tables.lock().unwrap();
        // A join that returns two `id` columns: the JSON row keeps one, the
        // origins keep both, in column order.
        let sources = [
            ("id", Some(16_384), Some(1)),
            ("title", Some(16_384), Some(2)),
            ("id", Some(16_390), Some(1)),
            ("name", Some(16_390), Some(3)),
            ("note", Some(16_400), Some(2)),
            ("n", None, None),
            ("zero", Some(0), Some(0)),
        ];
        let origins = origins_of(&sources, &tables).unwrap();
        assert_eq!(
            Value::Array(origins),
            json!([
                {"name": "id", "table": "todos", "column": "id"},
                {"name": "title", "table": "todos", "column": "title"},
                {"name": "id", "table": "owners", "column": "id"},
                {"name": "name", "table": "owners", "column": "name"},
                {"name": "note", "table": "audit.events", "column": "note"},
                {"name": "n", "table": null, "column": null},
                {"name": "zero", "table": null, "column": null},
            ])
        );
    }

    #[test]
    fn an_unknown_table_or_column_gives_no_origins() {
        let catalog = catalog();
        let tables = catalog.tables.lock().unwrap();
        assert_eq!(origins_of(&[("x", Some(99), Some(1))], &tables), None);
        assert_eq!(origins_of(&[("x", Some(16_384), Some(9))], &tables), None);
        assert_eq!(origins_of(&[], &tables), Some(Vec::new()));
    }

    #[test]
    fn the_table_cache_is_bounded() {
        let catalog = Catalog::default();
        let rows = |from: i64, count: i64| -> Vec<CatalogRow> {
            (from..from + count)
                .map(|oid| catalog_row(oid, "public", "t", 1, "c"))
                .collect()
        };
        catalog.insert(rows(1, i64::try_from(TABLES_CACHED).unwrap()));
        assert_eq!(catalog.tables.lock().unwrap().len(), TABLES_CACHED);
        // One more table does not fit: the cache starts again with it.
        catalog.insert(rows(5_000, 1));
        let tables = catalog.tables.lock().unwrap();
        assert_eq!(tables.len(), 1);
        assert!(tables.contains_key(&5_000));
    }
}
