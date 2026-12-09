//! MySQL through `sqlx` (decision 215): `MySqlPool` runs the statements of
//! `hooks::sqlx`, and its rows are `sqlx::mysql::MySqlRow`. A query records
//! its SQL, parameters, rows as JSON objects, and columns (`fields`). In
//! replay, `replay` gives the recorded rows to `sqlx` over a socket in the
//! app. In a seeded replay the pool goes to the seeded MySQL (decision 227).

use std::collections::HashSet;
use std::path::Path;

use reproit_engine::bridge::{Address, Store};
use reproit_record::{Call, System};
use reproit_wire_mysql::{Column, value};
use serde_json::{Value, json};
use sqlx::mysql::{MySqlColumn, MySqlConnectOptions, MySqlDatabaseError, MySqlRow, MySqlSslMode};
use sqlx::{Column as _, Executor as _, MySql, Row};

use super::sqlx::{
    Connection, Driver, Error, Param, PoolOptions, Query, QueryArguments, Run, Target,
};
use crate::mode;

mod replay;
mod types;

/// A MySQL pool. In replay it has no connection.
#[derive(Clone, Debug)]
pub struct MySqlPool {
    inner: Option<sqlx::MySqlPool>,
}

/// Arguments for `query_with`, as `sqlx::mysql::MySqlArguments`.
pub type MySqlArguments = QueryArguments;

/// One connection of a pool, as `sqlx::mysql::MySqlConnection`.
pub type MySqlConnection = Connection<MySql>;

/// The `sqlx::mysql` names.
pub mod mysql {
    pub use super::{
        MySqlArguments, MySqlConnection, MySqlPool, MySqlPoolOptions, MySqlQueryResult,
    };
    pub use sqlx::mysql::MySqlRow;
}

/// The SQLSTATE code and the MySQL error number, so that app code that
/// checks them behaves the same in replay.
fn error_json(error: &sqlx::Error) -> Value {
    let mut json = super::sqlx::error_json(error);
    let mysql = error
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<MySqlDatabaseError>());
    json["number"] = json!(mysql.map(MySqlDatabaseError::number));
    json
}

impl MySqlPool {
    pub async fn connect(url: &str) -> Result<MySqlPool, Error> {
        MySqlPoolOptions::new().connect(url).await
    }
}

/// Pool settings, like `sqlx::mysql::MySqlPoolOptions`.
pub type MySqlPoolOptions = PoolOptions<MySql>;

impl MySqlPoolOptions {
    /// Replay opens no connection. A seeded replay connects to the seeded
    /// MySQL, whatever the app's URL says, because the URL is then a mask.
    pub async fn connect(self, url: &str) -> Result<MySqlPool, Error> {
        let options = self.0;
        let call = || Call::Database {
            system: System::Mysql,
            sql: "CONNECT".into(),
            params: Vec::new(),
        };
        let mut pool = None;
        let live = || async {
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
        Ok(MySqlPool { inner: pool })
    }
}

/// The bridge of the seeded MySQL, as `root` with no password, which the
/// CLI server allows.
fn seeded_options(seeded: &mode::SeededSql) -> Result<MySqlConnectOptions, sqlx::Error> {
    let options = MySqlConnectOptions::new()
        .username("root")
        .database(&seeded.database)
        .ssl_mode(MySqlSslMode::Disabled);
    let address = mode::seeded_address(Store::Mysql);
    Ok(
        match address.map_err(|e| sqlx::Error::Configuration(e.into()))? {
            #[cfg(unix)]
            Address::Unix(socket) => options.socket(socket),
            #[cfg(windows)]
            Address::Tcp(at) => options.host("127.0.0.1").port(at.port()),
        },
    )
}

/// The result of `execute`, like `sqlx::mysql::MySqlQueryResult`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MySqlQueryResult {
    rows_affected: u64,
    last_insert_id: u64,
}

impl MySqlQueryResult {
    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    pub fn last_insert_id(&self) -> u64 {
        self.last_insert_id
    }
}

type Statement<'q> = sqlx::query::Query<'q, MySql, sqlx::mysql::MySqlArguments>;

fn bind(param: Param, query: Statement<'_>) -> Statement<'_> {
    match param {
        Param::Null => query.bind(None::<String>),
        Param::Bool(value) => query.bind(value),
        Param::Int(value) => query.bind(value),
        Param::UInt(value) => query.bind(value),
        Param::Float(value) => query.bind(value),
        Param::Text(value) => query.bind(mode::seeded_text(value)),
        Param::Timestamp(value) => query.bind(value),
        Param::Uuid(value) => query.bind(value),
        Param::Json(value) => query.bind(sqlx::types::Json(value)),
    }
}

type Fetched = super::sqlx::Fetched<MySqlRow, MySqlQueryResult>;

impl MySqlPool {
    pub(super) fn target(&self) -> Target<'_, MySql> {
        self.inner.as_ref().map_or(Target::None, Target::Pool)
    }
}

impl Run for &MySqlPool {
    type Database = MySql;

    async fn run(self, query: Query, want_rows: bool) -> Result<Fetched, Error> {
        run(query, self.target(), want_rows).await
    }
}

impl Driver for MySql {
    type Done = MySqlQueryResult;
    const SYSTEM: System = System::Mysql;

    async fn run(
        query: Query,
        target: Target<'_, MySql>,
        want_rows: bool,
    ) -> Result<Fetched, Error> {
        run(query, target, want_rows).await
    }

    fn recorded_done(result: &Value) -> MySqlQueryResult {
        MySqlQueryResult {
            rows_affected: result["rows_affected"].as_u64().unwrap_or_default(),
            last_insert_id: result["last_insert_id"].as_u64().unwrap_or_default(),
        }
    }

    async fn replay_rows(result: &Value, dir: &Path) -> Result<Vec<MySqlRow>, String> {
        replay::rows(result, dir).await
    }

    fn error_json(error: &sqlx::Error) -> Value {
        error_json(error)
    }
}

async fn run(query: Query, target: Target<'_, MySql>, want_rows: bool) -> Result<Fetched, Error> {
    let call = || Call::Database {
        system: System::Mysql,
        sql: query.sql.clone(),
        params: query.params.iter().map(Param::to_json).collect(),
    };
    let expired = query.expired.clone();
    let query = &query;
    let live = move || async move {
        let mut connection = target.connection().await?;
        let inner = &mut *connection;
        let failed = |error: sqlx::Error| error_json(&error);
        let mut statement = sqlx::query(&query.sql);
        for param in query.params.iter().cloned() {
            statement = bind(param, statement);
        }
        let (rows, done) = if query.raw {
            let done = inner.execute(sqlx::raw_sql(&query.sql)).await;
            (Vec::new(), done.map_err(failed)?)
        } else if want_rows {
            let rows = inner.fetch_all(statement).await.map_err(failed)?;
            (rows, sqlx::mysql::MySqlQueryResult::default())
        } else {
            (Vec::new(), inner.execute(statement).await.map_err(failed)?)
        };
        // A query that gives rows counts them as affected, as for Postgres.
        let counted = (want_rows && !query.raw).then_some(rows.len() as u64);
        let done = MySqlQueryResult {
            rows_affected: counted.unwrap_or(done.rows_affected()),
            last_insert_id: done.last_insert_id(),
        };
        let result = result_json(&rows, done);
        Ok((result, Fetched::Live(rows, done)))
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

/// The recorded result. `sqlx` describes the columns only with a row, so a
/// result with no rows has no `fields`.
fn result_json(rows: &[MySqlRow], done: MySqlQueryResult) -> Value {
    let (json_rows, fields) = rows_json(rows);
    let mut result = json!({
        "rows": json_rows,
        "rows_affected": done.rows_affected,
        "last_insert_id": done.last_insert_id,
    });
    if !fields.is_empty() {
        result["fields"] = json!(fields);
    }
    result
}

/// The rows as JSON objects, so that the redaction rules read each value
/// by its column name, and the columns. A value or columns that cannot be
/// recorded, or two columns of one name, which an object cannot hold, make
/// the capture incomplete: an SDK fault never changes the live rows.
fn rows_json(rows: &[MySqlRow]) -> (Vec<Value>, Vec<Column>) {
    let described = rows.first().map_or(&[][..], Row::columns);
    let names: HashSet<&str> = described.iter().map(sqlx::Column::name).collect();
    let mut failed = (names.len() < described.len()).then(|| "two columns have one name".into());
    let describe =
        |c: &MySqlColumn| types::column(c).map_err(|e| format!("column {}: {e}", c.name()));
    let columns: Result<Vec<_>, _> = described.iter().map(describe).collect();
    let columns = columns.unwrap_or_else(|reason| {
        failed.get_or_insert(reason);
        Vec::new()
    });
    let mut json = Vec::with_capacity(rows.len());
    for row in rows {
        let mut object = serde_json::Map::new();
        for (index, column) in columns.iter().enumerate() {
            let value = cell(row, index, column).unwrap_or_else(|reason| {
                failed.get_or_insert_with(|| format!("column {}: {reason}", column.name));
                Value::Null
            });
            object.insert(column.name.clone(), value);
        }
        json.push(Value::Object(object));
    }
    if let Some(reason) = failed {
        mode::mark_incomplete(&format!("a database value is not recorded: {reason}"));
    }
    (json, columns)
}

/// One value. `sqlx` keeps the bytes of a value private, but `&[u8]`
/// decodes any value to its bytes when the type is not checked. A query
/// is a prepared statement, so its rows are in the binary protocol.
fn cell(row: &MySqlRow, index: usize, column: &Column) -> Result<Value, String> {
    match row.try_get_unchecked::<Option<&[u8]>, _>(index) {
        Ok(Some(bytes)) => value::to_json(column, bytes),
        Ok(None) => Ok(Value::Null),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests;
