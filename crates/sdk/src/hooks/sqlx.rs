//! `reproit::sqlx`: the `sqlx` API for every database. A statement runs on
//! an executor, as in `sqlx`: a `PgPool` (`sqlx_postgres`) or a `MySqlPool`
//! (`sqlx_mysql`), or one connection of a pool (`&mut *conn`, `&mut *tx`,
//! see `transaction`). The adapter of its database records and replays it. So
//! `query_as::<_, O>` gets its database from the executor, as in `sqlx`,
//! and app code changes only paths.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reproit_engine::deadline::Expired;
use reproit_record::System;
use serde_json::{Value, json};
use sqlx::error::DatabaseError;
pub use sqlx::mysql::MySqlRow;
pub use sqlx::postgres::PgRow;
pub use sqlx::{FromRow, MySql, Postgres, Row};

use crate::mode::{self, HookError};

pub use super::sqlx_mysql::{
    MySqlArguments, MySqlConnection, MySqlPool, MySqlPoolOptions, MySqlQueryResult, mysql,
};
pub use super::sqlx_postgres::{
    PgArguments, PgConnection, PgPool, PgPoolOptions, PgQueryResult, postgres,
};
pub use transaction::{Connection, PoolConnection, Transaction};

mod transaction;

type Res<T> = Result<T, Error>;
type RowOf<E> = <<E as Run>::Database as sqlx::Database>::Row;
type Done<E> = <<E as Run>::Database as Driver>::Done;

mod sealed {
    /// Only the databases and executors of this crate run statements.
    pub trait Sealed {}
}

impl sealed::Sealed for Postgres {}
impl sealed::Sealed for MySql {}
impl sealed::Sealed for &PgPool {}
impl sealed::Sealed for &MySqlPool {}
impl<DB: Driver> sealed::Sealed for &mut Connection<DB> {}

/// The live rows and result, or in replay the recorded result.
#[doc(hidden)]
pub enum Fetched<R, D> {
    Live(Vec<R>, D),
    Recorded(Value),
}

/// `Postgres` or `MySql`: its adapter records and replays a statement.
pub trait Driver: sqlx::Database + sealed::Sealed {
    /// The result of `execute`.
    type Done;
    #[doc(hidden)]
    const SYSTEM: System;

    #[doc(hidden)]
    fn run(
        query: Query,
        target: Target<'_, Self>,
        rows: bool,
    ) -> impl Future<Output = Res<Fetched<Self::Row, Self::Done>>> + Send;

    #[doc(hidden)]
    fn recorded_done(result: &Value) -> Self::Done;

    #[doc(hidden)]
    fn replay_rows(
        result: &Value,
        dir: &Path,
    ) -> impl Future<Output = Result<Vec<Self::Row>, String>> + Send;

    /// The recorded form of a live error.
    #[doc(hidden)]
    fn error_json(error: &sqlx::Error) -> Value;
}

/// What runs a statement, as `sqlx::Executor`: `&PgPool`, `&MySqlPool`, or
/// a connection (`&mut *conn`, `&mut *tx`). App code names it in bounds,
/// such as `E: Executor<'e, Database = Postgres>`.
pub trait Executor<'e>: Run {}

impl<E: Run> Executor<'_> for E {}

/// The statements of `Executor`. The query functions take it, and not
/// `Executor<'e>`: a lifetime that only a bound names makes the future of
/// a handler fail the `Send` check of the compiler.
#[doc(hidden)]
pub trait Run: Send + sealed::Sealed {
    type Database: Driver;

    fn run(
        self,
        query: Query,
        rows: bool,
    ) -> impl Future<Output = Res<FetchedOf<Self::Database>>> + Send;
}

type FetchedOf<DB> = Fetched<<DB as sqlx::Database>::Row, <DB as Driver>::Done>;

/// Where a statement runs live. In replay a pool has no connection.
#[doc(hidden)]
pub enum Target<'e, DB: sqlx::Database> {
    Pool(&'e sqlx::Pool<DB>),
    Connection(&'e mut Live<DB>),
    None,
}

/// The live part of a pool connection. It leaves the pool at its first
/// statement, inside the call of that statement. So a kill while the pool
/// has no free connection leaves that statement pending (decision 240), and
/// an acquire error is the recorded error of the statement.
#[doc(hidden)]
pub enum Live<DB: sqlx::Database> {
    None,
    Pool(sqlx::Pool<DB>),
    Held(sqlx::pool::PoolConnection<DB>),
}

impl<DB: Driver> Live<DB> {
    async fn get(&mut self) -> Result<&mut sqlx::pool::PoolConnection<DB>, Value> {
        if let Live::Pool(pool) = self {
            *self = Live::Held(pool.acquire().await.map_err(|e| DB::error_json(&e))?);
        }
        match self {
            Live::Held(connection) => Ok(connection),
            Live::None | Live::Pool(_) => {
                Err(json!({ "code": null, "message": "pool has no connection" }))
            }
        }
    }
}

/// The connection that runs one live statement: one from the pool, or the
/// connection of the app.
#[doc(hidden)]
pub enum LiveConnection<'e, DB: sqlx::Database> {
    Acquired(sqlx::pool::PoolConnection<DB>),
    Borrowed(&'e mut sqlx::pool::PoolConnection<DB>),
}

impl<'e, DB: Driver> Target<'e, DB> {
    /// A pool gives one connection for the statement, as `sqlx` does.
    pub(super) async fn connection(self) -> Result<LiveConnection<'e, DB>, Value> {
        match self {
            Target::Pool(pool) => {
                let acquired = pool.acquire().await.map_err(|e| DB::error_json(&e))?;
                Ok(LiveConnection::Acquired(acquired))
            }
            Target::Connection(live) => Ok(LiveConnection::Borrowed(live.get().await?)),
            Target::None => Err(json!({ "code": null, "message": "pool has no connection" })),
        }
    }
}

impl<DB: sqlx::Database> std::ops::Deref for LiveConnection<'_, DB> {
    type Target = DB::Connection;

    fn deref(&self) -> &DB::Connection {
        match self {
            LiveConnection::Acquired(connection) => connection,
            LiveConnection::Borrowed(connection) => connection,
        }
    }
}

impl<DB: sqlx::Database> std::ops::DerefMut for LiveConnection<'_, DB> {
    fn deref_mut(&mut self) -> &mut DB::Connection {
        match self {
            LiveConnection::Acquired(connection) => connection,
            LiveConnection::Borrowed(connection) => connection,
        }
    }
}

/// A database error with its SQLSTATE code, and for MySQL its error
/// number. The same in record and replay.
#[derive(Clone, Debug, thiserror::Error)]
#[error("database error{}: {message}", code.as_ref().map(|c| format!(" {c}")).unwrap_or_default())]
pub struct Error {
    code: Option<String>,
    number: Option<u16>,
    message: String,
}

/// The MySQL errors that `sqlx` reads as a unique violation (`ER_DUP_*`).
const MYSQL_UNIQUE: [u16; 3] = [1062, 1169, 1586];

impl Error {
    /// The SQLSTATE code.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// The MySQL error number, such as 1062 for a duplicate key. Postgres
    /// errors have none.
    pub fn number(&self) -> Option<u16> {
        self.number
    }

    pub fn is_unique_violation(&self) -> bool {
        self.code() == Some("23505") || self.number.is_some_and(|n| MYSQL_UNIQUE.contains(&n))
    }

    pub(super) fn from_hook(error: HookError) -> Error {
        match error {
            HookError::Failed(value) => Error {
                code: value["code"].as_str().map(str::to_owned),
                number: value["number"].as_u64().and_then(|n| u16::try_from(n).ok()),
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

    pub(super) fn without_code(message: String) -> Error {
        Error {
            code: None,
            number: None,
            message,
        }
    }
}

/// Pool settings, like `sqlx::pool::PoolOptions`: `PgPoolOptions` and
/// `MySqlPoolOptions`. Each adapter has its own `connect`.
#[derive(Debug)]
pub struct PoolOptions<DB: sqlx::Database>(pub(super) sqlx::pool::PoolOptions<DB>);

impl<DB: sqlx::Database> PoolOptions<DB> {
    pub fn new() -> PoolOptions<DB> {
        PoolOptions(sqlx::pool::PoolOptions::new())
    }

    #[must_use]
    pub fn max_connections(self, max: u32) -> PoolOptions<DB> {
        PoolOptions(self.0.max_connections(max))
    }

    #[must_use]
    pub fn min_connections(self, min: u32) -> PoolOptions<DB> {
        PoolOptions(self.0.min_connections(min))
    }

    #[must_use]
    pub fn acquire_timeout(self, timeout: Duration) -> PoolOptions<DB> {
        PoolOptions(self.0.acquire_timeout(timeout))
    }
}

impl<DB: sqlx::Database> Clone for PoolOptions<DB> {
    fn clone(&self) -> PoolOptions<DB> {
        PoolOptions(self.0.clone())
    }
}

impl<DB: sqlx::Database> Default for PoolOptions<DB> {
    fn default() -> PoolOptions<DB> {
        PoolOptions::new()
    }
}

/// The JSON of a failed query, with its SQLSTATE code.
pub(super) fn error_json(error: &sqlx::Error) -> Value {
    let code = error.as_database_error().and_then(DatabaseError::code);
    json!({ "code": code, "message": error.to_string() })
}

/// In replay, a statement with no end ends at the deadline of its session,
/// with the error of the server (decision 303). The SDK waits the real time:
/// the CLI ends the replay at the recorded wait, so a later deadline never
/// ends it. In seeded replay a virtual timer would also end statements that
/// the seeded server answers.
pub(super) async fn ended(expired: Option<Box<Expired>>) -> HookError {
    let Some(expired) = expired else {
        return std::future::pending().await;
    };
    tokio::time::sleep(Duration::from_millis(expired.ms)).await;
    // The text of `sqlx::Error::Database`: MySQL adds its number and state.
    let text = match expired.number {
        Some(number) => format!("{number} ({}): {}", expired.sqlstate, expired.message),
        None => expired.message.to_owned(),
    };
    HookError::Failed(json!({
        "code": expired.sqlstate,
        "number": expired.number,
        "message": format!("error returned from database: {text}"),
    }))
}

/// The sandbox allows the socket of the row server only in this directory.
fn replay_dir() -> Result<PathBuf, Error> {
    let socket = mode::replay_socket().map(|(socket, _)| socket);
    let dir = socket.as_deref().and_then(Path::parent).map(Path::to_owned);
    dir.ok_or_else(|| Error::without_code("replay rows: no replay socket".into()))
}

/// A query parameter. Its JSON form enters the call key.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Null,
    Bool(bool),
    Int(i64),
    /// A MySQL `BIGINT UNSIGNED`, such as a `last_insert_id`.
    UInt(u64),
    Float(f64),
    Text(String),
    Timestamp(DateTime<Utc>),
    Uuid(uuid::Uuid),
    Json(Value),
}

impl Param {
    pub(super) fn to_json(&self) -> Value {
        match self {
            Param::Null => Value::Null,
            Param::Bool(value) => json!(value),
            Param::Int(value) => json!(value),
            Param::UInt(value) => json!(value),
            Param::Float(value) => json!(value),
            Param::Text(value) => json!(value),
            Param::Timestamp(value) => json!({ "timestamptz": value.to_rfc3339() }),
            Param::Uuid(value) => json!({ "uuid": value.to_string() }),
            Param::Json(value) => json!({ "json": value }),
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

param_from!(bool => Bool, i64 => Int, i32 => Int, i16 => Int, i8 => Int, u32 => Int,
    u16 => Int, u8 => Int, u64 => UInt, f64 => Float, f32 => Float, String => Text,
    &str => Text, &String => Text, DateTime<Utc> => Timestamp, uuid::Uuid => Uuid,
    Value => Json);

impl<T: Into<Param>> From<Option<T>> for Param {
    fn from(value: Option<T>) -> Param {
        value.map_or(Param::Null, Into::into)
    }
}

/// One SQL statement with parameters. Its rows are `PgRow` or `MySqlRow`.
pub struct Query {
    pub(super) sql: String,
    pub(super) params: Vec<Param>,
    /// `raw_sql`: no parameters, and no prepared statement.
    pub(super) raw: bool,
    /// The deadline of the session that runs it (decision 303). Boxed: a
    /// query is in every future of a statement.
    pub(super) expired: Option<Box<Expired>>,
}

pub fn query(sql: &str) -> Query {
    Query {
        sql: sql.to_owned(),
        params: Vec::new(),
        raw: false,
        expired: None,
    }
}

/// Several statements without parameters, for migrations.
pub fn raw_sql(sql: &str) -> Query {
    Query {
        raw: true,
        ..query(sql)
    }
}

/// As `sqlx::query_as`: rows decode into `O` with `sqlx::FromRow`. `DB` is
/// the database of the executor, as in `query_as::<_, O>`.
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

/// As `sqlx::query_scalar`: rows give their first column as `O`.
pub fn query_scalar<DB, O>(sql: &str) -> QueryScalar<DB, O> {
    QueryScalar(query_as(sql))
}

pub struct QueryScalar<DB, O>(QueryAs<DB, (O,)>);

/// `PgArguments` and `MySqlArguments`. The `sqlx` types are opaque binary,
/// so this one keeps the values to record them as params.
#[derive(Clone, Debug, Default)]
pub struct QueryArguments(Vec<Param>);

impl QueryArguments {
    /// As `sqlx::Arguments::add`: it never fails, but app code unwraps it.
    pub fn add(&mut self, value: impl Into<Param>) -> Result<(), sqlx::error::BoxDynError> {
        self.0.push(value.into());
        Ok(())
    }
}

/// As `sqlx::query_with`. `QueryArguments` is the one argument type, so
/// `DB` is not a parameter here: nothing would infer it.
pub fn query_with<A: Into<QueryArguments>>(sql: &str, arguments: A) -> Query {
    let params = arguments.into().0;
    Query {
        params,
        ..query(sql)
    }
}

pub fn query_as_with<DB, O, A: Into<QueryArguments>>(sql: &str, arguments: A) -> QueryAs<DB, O> {
    QueryAs {
        query: query_with(sql, arguments),
        row: PhantomData,
    }
}

pub fn query_scalar_with<DB, O, A>(sql: &str, arguments: A) -> QueryScalar<DB, O>
where
    A: Into<QueryArguments>,
{
    QueryScalar(query_as_with(sql, arguments))
}

impl Query {
    #[must_use]
    pub fn bind(mut self, value: impl Into<Param>) -> Query {
        self.params.push(value.into());
        self
    }

    pub async fn execute<E: Run>(self, executor: E) -> Res<Done<E>> {
        Ok(match executor.run(self, false).await? {
            Fetched::Live(_, done) => done,
            Fetched::Recorded(result) => E::Database::recorded_done(&result),
        })
    }

    pub async fn fetch_all<E: Run>(self, executor: E) -> Res<Vec<RowOf<E>>> {
        match executor.run(self, true).await? {
            Fetched::Live(rows, _) => Ok(rows),
            Fetched::Recorded(result) => {
                let replayed = E::Database::replay_rows(&result, &replay_dir()?).await;
                replayed.map_err(Error::without_code)
            }
        }
    }

    pub async fn fetch_optional<E: Run>(self, executor: E) -> Res<Option<RowOf<E>>> {
        Ok(self.fetch_all(executor).await?.into_iter().next())
    }

    pub async fn fetch_one<E: Run>(self, executor: E) -> Res<RowOf<E>> {
        one(self.fetch_all(executor).await?)
    }
}

impl<DB, O> QueryAs<DB, O> {
    #[must_use]
    pub fn bind(mut self, value: impl Into<Param>) -> QueryAs<DB, O> {
        self.query = self.query.bind(value);
        self
    }
}

/// `O` decodes from a row of `DB`, as `sqlx::query_as` asks.
impl<DB: Driver, O: for<'r> FromRow<'r, DB::Row>> QueryAs<DB, O> {
    pub async fn fetch_all<E: Run<Database = DB>>(self, executor: E) -> Res<Vec<O>> {
        let rows = self.query.fetch_all(executor).await?;
        rows.iter().map(decode).collect()
    }

    pub async fn fetch_optional<E: Run<Database = DB>>(self, executor: E) -> Res<Option<O>> {
        let row = self.query.fetch_optional(executor).await?;
        row.as_ref().map(decode).transpose()
    }

    pub async fn fetch_one<E: Run<Database = DB>>(self, executor: E) -> Res<O> {
        decode(&self.query.fetch_one(executor).await?)
    }
}

impl<DB, O> QueryScalar<DB, O> {
    #[must_use]
    pub fn bind(self, value: impl Into<Param>) -> QueryScalar<DB, O> {
        QueryScalar(self.0.bind(value))
    }
}

impl<DB: Driver, O> QueryScalar<DB, O>
where
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    pub async fn fetch_all<E: Run<Database = DB>>(self, executor: E) -> Res<Vec<O>> {
        let rows = self.0.fetch_all(executor).await?;
        Ok(rows.into_iter().map(|(value,)| value).collect())
    }

    pub async fn fetch_optional<E: Run<Database = DB>>(self, executor: E) -> Res<Option<O>> {
        Ok(self.0.fetch_optional(executor).await?.map(|(value,)| value))
    }

    pub async fn fetch_one<E: Run<Database = DB>>(self, executor: E) -> Res<O> {
        Ok(self.0.fetch_one(executor).await?.0)
    }
}

fn one<T>(rows: Vec<T>) -> Res<T> {
    rows.into_iter()
        .next()
        .ok_or_else(|| Error::without_code("no rows returned".into()))
}

fn decode<R: Row, O: for<'r> FromRow<'r, R>>(row: &R) -> Res<O> {
    O::from_row(row).map_err(|error| Error::without_code(error.to_string()))
}
