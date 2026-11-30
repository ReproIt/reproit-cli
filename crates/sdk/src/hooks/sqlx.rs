//! Postgres through `sqlx`. Replaces `sqlx::Pool::connect`, `sqlx::query`,
//! and `sqlx::raw_sql`.
//!
//! Each query records its SQL, its parameters, and its rows as JSON. The app
//! gets typed rows through `serde` from that JSON in every mode, so record
//! and replay run the same code. In replay no socket is opened.

use chrono::{DateTime, Utc};
use reproit_record::Call;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgArguments, PgPoolOptions, PgRow};
use sqlx::{Column, Row, TypeInfo};

use crate::mode::{self, HookError};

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
            HookError::Diverged(reason) => Error {
                code: None,
                message: format!("reproit replay diverged: {reason}"),
            },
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

impl PgPool {
    pub async fn connect(url: &str) -> Result<PgPool, Error> {
        PgPool::connect_with(PgPoolOptions::new(), url).await
    }

    pub async fn connect_with(options: PgPoolOptions, url: &str) -> Result<PgPool, Error> {
        let call = || Call::Database {
            sql: "CONNECT".into(),
            params: Vec::new(),
        };
        let mut pool = None;
        let live = || async {
            let connected = options.connect(url).await.map_err(|e| error_json(&e))?;
            pool = Some(connected);
            Ok(json!({ "connected": true }))
        };
        mode::effect(call, live).await.map_err(Error::from_hook)?;
        Ok(PgPool { inner: pool })
    }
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
        query: sqlx::query::Query<'_, sqlx::Postgres, PgArguments>,
    ) -> sqlx::query::Query<'_, sqlx::Postgres, PgArguments> {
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

/// One SQL statement with parameters.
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
        sql: sql.to_owned(),
        params: Vec::new(),
        raw: true,
    }
}

impl Query {
    #[must_use]
    pub fn bind(mut self, value: impl Into<Param>) -> Query {
        self.params.push(value.into());
        self
    }

    /// Runs the statement and returns the rows affected.
    pub async fn execute(self, pool: &PgPool) -> Result<u64, Error> {
        let result = self.run(pool, false).await?;
        Ok(result["rows_affected"].as_u64().unwrap_or_default())
    }

    pub async fn fetch_all<T: DeserializeOwned>(self, pool: &PgPool) -> Result<Vec<T>, Error> {
        let result = self.run(pool, true).await?;
        let rows = result["rows"].as_array().cloned().unwrap_or_default();
        rows.into_iter().map(decode_row).collect()
    }

    pub async fn fetch_optional<T: DeserializeOwned>(
        self,
        pool: &PgPool,
    ) -> Result<Option<T>, Error> {
        let mut rows = self.fetch_all(pool).await?;
        Ok(if rows.is_empty() {
            None
        } else {
            Some(rows.swap_remove(0))
        })
    }

    pub async fn fetch_one<T: DeserializeOwned>(self, pool: &PgPool) -> Result<T, Error> {
        self.fetch_optional(pool).await?.ok_or_else(|| Error {
            code: None,
            message: "no rows returned".into(),
        })
    }

    async fn run(self, pool: &PgPool, want_rows: bool) -> Result<Value, Error> {
        let call = || Call::Database {
            sql: self.sql.clone(),
            params: self.params.iter().map(Param::to_json).collect(),
        };
        let live = || async {
            let Some(inner) = &pool.inner else {
                return Err(json!({ "code": null, "message": "pool has no connection" }));
            };
            if self.raw {
                let done = sqlx::raw_sql(&self.sql)
                    .execute(inner)
                    .await
                    .map_err(|e| error_json(&e))?;
                return Ok(json!({ "rows": [], "rows_affected": done.rows_affected() }));
            }
            let mut query = sqlx::query(&self.sql);
            for param in self.params.iter().cloned() {
                query = param.bind(query);
            }
            if want_rows {
                let rows = query.fetch_all(inner).await.map_err(|e| error_json(&e))?;
                let rows: Vec<Value> = rows.iter().map(row_json).collect::<Result<_, _>>()?;
                Ok(json!({ "rows": rows, "rows_affected": rows.len() }))
            } else {
                let done = query.execute(inner).await.map_err(|e| error_json(&e))?;
                Ok(json!({ "rows": [], "rows_affected": done.rows_affected() }))
            }
        };
        mode::effect(call, live).await.map_err(Error::from_hook)
    }
}

fn decode_row<T: DeserializeOwned>(row: Value) -> Result<T, Error> {
    serde_json::from_value(row).map_err(|error| Error {
        code: None,
        message: format!("row does not fit the target type: {error}"),
    })
}

/// One row as a JSON object, by column type.
fn row_json(row: &PgRow) -> Result<Value, Value> {
    let mut object = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let type_name = column.type_info().name().to_ascii_uppercase();
        let value = column_json(row, index, &type_name).map_err(|message| {
            json!({ "code": null, "message": format!("column {}: {message}", column.name()) })
        })?;
        object.insert(column.name().to_owned(), value);
    }
    Ok(Value::Object(object))
}

fn column_json(row: &PgRow, index: usize, type_name: &str) -> Result<Value, String> {
    let text = |e: sqlx::Error| e.to_string();
    Ok(match type_name {
        "INT2" => json!(row.try_get::<Option<i16>, _>(index).map_err(text)?),
        "INT4" => json!(row.try_get::<Option<i32>, _>(index).map_err(text)?),
        "INT8" => json!(row.try_get::<Option<i64>, _>(index).map_err(text)?),
        "FLOAT4" => json!(row.try_get::<Option<f32>, _>(index).map_err(text)?),
        "FLOAT8" => json!(row.try_get::<Option<f64>, _>(index).map_err(text)?),
        "BOOL" => json!(row.try_get::<Option<bool>, _>(index).map_err(text)?),
        "TIMESTAMPTZ" => json!(
            row.try_get::<Option<DateTime<Utc>>, _>(index)
                .map_err(text)?
                .map(|time| time.to_rfc3339())
        ),
        "UUID" => json!(
            row.try_get::<Option<uuid::Uuid>, _>(index)
                .map_err(text)?
                .map(|id| id.to_string())
        ),
        "JSON" | "JSONB" => row
            .try_get::<Option<sqlx::types::Json<Value>>, _>(index)
            .map_err(text)?
            .map_or(Value::Null, |json| json.0),
        "TEXT" | "VARCHAR" | "NAME" | "BPCHAR" => {
            json!(row.try_get::<Option<String>, _>(index).map_err(text)?)
        }
        other => return Err(format!("type {other} is not supported")),
    })
}
