//! Postgres through `sqlx` (trial 15): `PgPool` runs the statements of
//! `hooks::sqlx`, and its rows are `sqlx::postgres::PgRow`. A query records
//! its SQL, its parameters, its rows as JSON, the name and type OID of each
//! column (`fields`, as the TypeScript SDK records them), and the types of
//! one database that they reach (`types`). In replay, `replay` gives the
//! recorded rows to `sqlx` over a socket in the app. In a seeded replay the
//! pool goes to the seeded Postgres, and each query runs live. A result
//! also gets the origin of each column (`origins`) and the server version
//! (`server_version_num`), so seeded replay can put the recorded rows back
//! into the right tables.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};

use reproit_engine::bridge::{Address, Store};
use reproit_record::{Call, System};
use reproit_wire_postgres::types::PgTypes;
use reproit_wire_postgres::value as pg_value;
use serde_json::{Value, json};
use sqlx::Column;
use sqlx::postgres::{PgColumn, PgConnectOptions, PgRow, PgSslMode};
use sqlx::{Executor as _, Postgres, Row};

use super::sqlx::{
    Connection, Driver, Error, Param, PoolOptions, Query, QueryArguments, Run, Target, error_json,
};
use crate::mode::{self, SeededSql};

#[cfg(test)]
use super::sqlx::{query, raw_sql};

mod replay;
mod types;

use types::Describe as _;

/// A Postgres pool. In replay it has no connection.
#[derive(Clone, Debug)]
pub struct PgPool {
    inner: Option<sqlx::PgPool>,
}

/// Arguments for `query_with`, as `sqlx::postgres::PgArguments`.
pub type PgArguments = QueryArguments;

/// One connection of a pool, as `sqlx::postgres::PgConnection`.
pub type PgConnection = Connection<Postgres>;

/// The `sqlx::postgres` names.
pub mod postgres {
    pub use super::{PgArguments, PgConnection, PgPool, PgPoolOptions, PgQueryResult};
    pub use sqlx::postgres::PgRow;
}

impl PgPool {
    pub async fn connect(url: &str) -> Result<PgPool, Error> {
        PgPoolOptions::new().connect(url).await
    }
}

/// Pool settings, like `sqlx::postgres::PgPoolOptions`.
pub type PgPoolOptions = PoolOptions<Postgres>;

impl PgPoolOptions {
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
            let connected = match mode::seeded().and_then(|seeded| seeded.sql.as_ref()) {
                Some(seeded) => match seeded_options(seeded) {
                    Ok(seeded) => options.connect_with(seeded).await,
                    Err(error) => Err(error),
                },
                None => options.connect(url).await,
            };
            pool = Some(connected.map_err(|e| error_json(&e))?);
            Ok(json!({ "connected": true }))
        };
        mode::effect(call, live).await.map_err(Error::from_hook)?;
        Ok(PgPool { inner: pool })
    }
}

/// The bridge of the seeded Postgres as `reproit` with no password, built
/// from parts so a path with spaces needs no escaping.
fn seeded_options(seeded: &SeededSql) -> Result<PgConnectOptions, sqlx::Error> {
    let options = PgConnectOptions::new_without_pgpass()
        .username("reproit")
        .database(&seeded.database)
        .ssl_mode(PgSslMode::Disable);
    let address = mode::seeded_address(Store::Postgres);
    Ok(
        match address.map_err(|e| sqlx::Error::Configuration(e.into()))? {
            #[cfg(unix)]
            Address::Unix(socket) => options
                .socket(socket.parent().unwrap_or(&socket))
                .port(5432),
            #[cfg(windows)]
            Address::Tcp(at) => options.host("127.0.0.1").port(at.port()),
        },
    )
}

fn bind(
    param: Param,
    query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match param {
        Param::Null => query.bind(None::<String>),
        Param::Bool(value) => query.bind(value),
        Param::Int(value) => query.bind(value),
        // Postgres has no unsigned type. A value past `i64::MAX` goes as text,
        // so the server rejects it with its own type error.
        Param::UInt(value) => match i64::try_from(value) {
            Ok(value) => query.bind(value),
            Err(_) => query.bind(value.to_string()),
        },
        Param::Float(value) => query.bind(value),
        Param::Text(value) => query.bind(mode::seeded_text(value)),
        Param::Timestamp(value) => query.bind(value),
        Param::Uuid(value) => query.bind(value),
        Param::Json(value) => query.bind(sqlx::types::Json(value)),
    }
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

type Fetched = super::sqlx::Fetched<PgRow, PgQueryResult>;

impl PgPool {
    pub(super) fn target(&self) -> Target<'_, Postgres> {
        self.inner.as_ref().map_or(Target::None, Target::Pool)
    }
}

impl Run for &PgPool {
    type Database = Postgres;

    async fn run(self, query: Query, want_rows: bool) -> Result<Fetched, Error> {
        run(query, self.target(), want_rows).await
    }
}

impl Driver for Postgres {
    type Done = PgQueryResult;
    const SYSTEM: System = System::Postgres;

    async fn run(
        query: Query,
        target: Target<'_, Postgres>,
        want_rows: bool,
    ) -> Result<Fetched, Error> {
        run(query, target, want_rows).await
    }

    fn recorded_done(result: &Value) -> PgQueryResult {
        let rows_affected = result["rows_affected"].as_u64().unwrap_or_default();
        PgQueryResult { rows_affected }
    }

    async fn replay_rows(result: &Value, dir: &Path) -> Result<Vec<PgRow>, String> {
        replay::rows(result, dir).await
    }

    fn error_json(error: &sqlx::Error) -> Value {
        error_json(error)
    }
}

async fn run(
    query: Query,
    target: Target<'_, Postgres>,
    want_rows: bool,
) -> Result<Fetched, Error> {
    let call = || Call::Database {
        system: System::Postgres,
        sql: query.sql.clone(),
        params: query.params.iter().map(Param::to_json).collect(),
    };
    let expired = query.expired.clone();
    let query = &query;
    let live = move || async move {
        let mut connection = target.connection().await?;
        let inner = &mut *connection;
        let (rows, rows_affected) = if query.raw {
            let done = inner.execute(sqlx::raw_sql(&query.sql)).await;
            (
                Vec::new(),
                done.map_err(|e| error_json(&e))?.rows_affected(),
            )
        } else {
            let mut statement = sqlx::query(&query.sql);
            for param in query.params.iter().cloned() {
                statement = bind(param, statement);
            }
            if want_rows {
                let rows = inner
                    .fetch_all(statement)
                    .await
                    .map_err(|e| error_json(&e))?;
                let count = rows.len() as u64;
                (rows, count)
            } else {
                let done = inner.execute(statement).await.map_err(|e| error_json(&e))?;
                (Vec::new(), done.rows_affected())
            }
        };
        // sqlx gives the row description only with a row, so a result
        // with no rows has no fields or origins to name.
        let columns = rows.first().map_or(&[][..], Row::columns);
        let (json_rows, catalog) = rows_json(&mut *inner, &rows).await;
        let mut result = json!({ "rows": json_rows, "rows_affected": rows_affected });
        if !columns.is_empty() {
            result["fields"] = columns.iter().map(field_json).collect();
        }
        if let Some(types) = catalog.to_json() {
            result["types"] = types;
        }
        add_origins(inner, columns, &mut result).await;
        Ok((result, Fetched::Live(rows, PgQueryResult { rows_affected })))
    };
    mode::effect_with(
        call,
        live,
        Fetched::Recorded,
        Box::pin(super::sqlx::ended(expired)),
    )
    .await
    .map_err(Error::from_hook)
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
async fn rows_json(connection: &mut sqlx::PgConnection, rows: &[PgRow]) -> (Vec<Value>, PgTypes) {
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
        && CATALOG.version(connection).await >= Some(140_000)
        && let Err(reason) = catalog.add_ranges(connection).await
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

/// Adds `server_version_num` and `origins` to a live result. Off mode skips
/// it. When the catalog cannot be read, the key is left out, so the result
/// reads like one from before origins, and the app never sees the error.
async fn add_origins(
    connection: &mut sqlx::PgConnection,
    columns: &[PgColumn],
    result: &mut Value,
) {
    if mode::mode() == mode::Mode::Off {
        return;
    }
    let version = CATALOG.version(connection).await;
    let origins = CATALOG.origins(connection, columns).await;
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
/// catalog query for each new table. This is driver work: it runs on the
/// connection of the statement, also in a transaction, as the type queries
/// of `sqlx` do. It is never recorded or replayed.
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
    async fn version(&self, connection: &mut sqlx::PgConnection) -> Option<i64> {
        if let Some(version) = self.version.get() {
            return Some(*version);
        }
        let sql = "SELECT current_setting('server_version_num')::int8";
        let version: i64 = sqlx::query_scalar(sql).fetch_one(connection).await.ok()?;
        Some(*self.version.get_or_init(|| version))
    }

    async fn origins(
        &self,
        connection: &mut sqlx::PgConnection,
        columns: &[PgColumn],
    ) -> Option<Vec<Value>> {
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
                .fetch_all(connection)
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
