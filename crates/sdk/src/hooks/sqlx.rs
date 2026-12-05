//! `reproit::sqlx`: the `sqlx` API for every database. A statement runs on
//! a `PgPool` (`sqlx_postgres`) or a `MySqlPool` (`sqlx_mysql`), which
//! records and replays it. So `query_as::<_, O>` gets its database from the
//! pool, as in `sqlx`, and app code changes only paths.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::error::DatabaseError;
pub use sqlx::mysql::MySqlRow;
pub use sqlx::postgres::PgRow;
pub use sqlx::{FromRow, MySql, Postgres, Row};

use crate::mode::{self, HookError};

pub use super::sqlx_mysql::{MySqlArguments, MySqlPool, MySqlPoolOptions, MySqlQueryResult, mysql};
pub use super::sqlx_postgres::{PgArguments, PgPool, PgPoolOptions, PgQueryResult, postgres};

type RowOf<P> = <<P as QueryPool>::Database as sqlx::Database>::Row;

type Res<T> = Result<T, Error>;

mod sealed {
    /// Only the pools of this crate run statements.
    pub trait Sealed {}
}

impl sealed::Sealed for PgPool {}
impl sealed::Sealed for MySqlPool {}

/// The live rows and result, or in replay the recorded result.
#[doc(hidden)]
pub enum Fetched<R, D> {
    Live(Vec<R>, D),
    Recorded(Value),
}

/// `PgPool` or `MySqlPool`: `run` records or replays a statement.
pub trait QueryPool: Sync + sealed::Sealed {
    type Database: sqlx::Database;
    /// The result of `execute`.
    type Done;

    fn run(
        &self,
        query: Query,
        rows: bool,
    ) -> impl Future<Output = Res<Fetched<RowOf<Self>, Self::Done>>> + Send;

    fn recorded_done(result: &Value) -> Self::Done;

    fn replay_rows(
        result: &Value,
        dir: &Path,
    ) -> impl Future<Output = Result<Vec<RowOf<Self>>, String>> + Send;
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

/// As `sqlx::query_as`: rows decode into `O` with `sqlx::FromRow`. `DB` is
/// the database of the pool, as in `query_as::<_, O>`.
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

    pub async fn execute<P: QueryPool>(self, pool: &P) -> Res<P::Done> {
        Ok(match pool.run(self, false).await? {
            Fetched::Live(_, done) => done,
            Fetched::Recorded(result) => P::recorded_done(&result),
        })
    }

    pub async fn fetch_all<P: QueryPool>(self, pool: &P) -> Res<Vec<RowOf<P>>> {
        match pool.run(self, true).await? {
            Fetched::Live(rows, _) => Ok(rows),
            Fetched::Recorded(result) => {
                let replayed = P::replay_rows(&result, &replay_dir()?).await;
                replayed.map_err(Error::without_code)
            }
        }
    }

    pub async fn fetch_optional<P: QueryPool>(self, pool: &P) -> Res<Option<RowOf<P>>> {
        Ok(self.fetch_all(pool).await?.into_iter().next())
    }

    pub async fn fetch_one<P: QueryPool>(self, pool: &P) -> Res<RowOf<P>> {
        one(self.fetch_all(pool).await?)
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
impl<DB: sqlx::Database, O: for<'r> FromRow<'r, DB::Row>> QueryAs<DB, O> {
    pub async fn fetch_all<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<Vec<O>> {
        let rows = self.query.fetch_all(pool).await?;
        rows.iter().map(decode).collect()
    }

    pub async fn fetch_optional<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<Option<O>> {
        let row = self.query.fetch_optional(pool).await?;
        row.as_ref().map(decode).transpose()
    }

    pub async fn fetch_one<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<O> {
        decode(&self.query.fetch_one(pool).await?)
    }
}

impl<DB, O> QueryScalar<DB, O> {
    #[must_use]
    pub fn bind(self, value: impl Into<Param>) -> QueryScalar<DB, O> {
        QueryScalar(self.0.bind(value))
    }
}

impl<DB: sqlx::Database, O> QueryScalar<DB, O>
where
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    pub async fn fetch_all<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<Vec<O>> {
        let rows = self.0.fetch_all(pool).await?;
        Ok(rows.into_iter().map(|(value,)| value).collect())
    }

    pub async fn fetch_optional<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<Option<O>> {
        Ok(self.0.fetch_optional(pool).await?.map(|(value,)| value))
    }

    pub async fn fetch_one<P: QueryPool<Database = DB>>(self, pool: &P) -> Res<O> {
        Ok(self.0.fetch_one(pool).await?.0)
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
