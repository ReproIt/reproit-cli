//! Redis. Replaces `redis::Client`, `redis::aio::MultiplexedConnection`, and
//! `redis::cmd(..).query_async`, with the same names and paths.
//!
//! Each command records its name, its arguments, and its reply as JSON. In
//! replay the client opens no connection. In a seeded replay each command
//! runs live on the seeded Redis, and the SDK reports it to the CLI.

use std::any::TypeId;
use std::time::Duration;

use reproit_record::Call;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::mode::{self, HookError};

/// The `redis::aio` names.
pub mod aio {
    pub use super::Connection as MultiplexedConnection;
}

pub use Error as RedisError;

#[derive(Clone, Debug, thiserror::Error)]
#[error("redis error: {message}")]
pub struct Error {
    message: String,
}

impl Error {
    fn from_hook(error: HookError) -> Error {
        let message = match error {
            HookError::Failed(value) => value.as_str().unwrap_or("command failed").to_owned(),
            HookError::Diverged(reason) => format!("reproit replay diverged: {reason}"),
        };
        Error { message }
    }
}

/// A Redis client. In replay it holds no client.
#[derive(Clone, Debug)]
pub struct Client {
    inner: Option<redis::Client>,
}

impl Client {
    /// Parses the URL. It opens no connection, so it is not an effect. In a
    /// seeded replay the client goes to the seeded Redis socket, because the
    /// app's URL is then a mask.
    pub fn open(url: impl AsRef<str>) -> Result<Client, Error> {
        let opened = match (mode::mode(), mode::seeded()) {
            (mode::Mode::Replay, None) => return Ok(Client { inner: None }),
            (mode::Mode::Replay, Some(seeded)) => {
                let address = redis::ConnectionAddr::Unix(seeded.redis_socket.clone());
                redis::Client::open(address)
            }
            _ => redis::Client::open(url.as_ref()),
        };
        opened
            .map(|inner| Client { inner: Some(inner) })
            .map_err(|error| Error {
                message: error.to_string(),
            })
    }

    /// A multiplexed connection with the default reply timeout.
    pub async fn connection(&self) -> Result<Connection, Error> {
        self.connect(redis::AsyncConnectionConfig::new()).await
    }

    pub async fn get_multiplexed_async_connection(&self) -> Result<Connection, Error> {
        self.connection().await
    }

    pub async fn get_multiplexed_async_connection_with_config(
        &self,
        config: &redis::AsyncConnectionConfig,
    ) -> Result<Connection, Error> {
        self.connect(config.clone()).await
    }

    /// A connection that waits for replies as long as `reply_timeout` says.
    /// `None` suits blocking commands such as `BRPOP`.
    pub async fn connection_with_timeout(
        &self,
        reply_timeout: Option<Duration>,
    ) -> Result<Connection, Error> {
        self.connect(redis::AsyncConnectionConfig::new().set_response_timeout(reply_timeout))
            .await
    }

    async fn connect(&self, config: redis::AsyncConnectionConfig) -> Result<Connection, Error> {
        let call = || Call::Cache {
            command: "CONNECT".into(),
            args: Vec::new(),
        };
        let live = || async {
            let Some(client) = &self.inner else {
                return Err(json!("client has no connection"));
            };
            let connection = client
                .get_multiplexed_async_connection_with_config(&config)
                .await
                .map_err(|error| json!(error.to_string()))?;
            Ok((json!("connected"), Some(connection)))
        };
        let inner = mode::effect_with(call, live, |_| None)
            .await
            .map_err(Error::from_hook)?;
        Ok(Connection { inner })
    }
}

#[derive(Clone)]
pub struct Connection {
    inner: Option<redis::aio::MultiplexedConnection>,
}

/// One command, like `redis::cmd`.
pub struct Cmd {
    name: String,
    args: Vec<Value>,
}

pub fn cmd(name: &str) -> Cmd {
    Cmd {
        name: name.to_owned(),
        args: Vec::new(),
    }
}

impl Cmd {
    /// Adds a string or number argument.
    pub fn arg(&mut self, value: impl Into<Arg>) -> &mut Cmd {
        self.args.push(value.into().0);
        self
    }

    /// `query`, by the name `redis` uses. `()` takes any reply.
    pub async fn query_async<T: DeserializeOwned + 'static>(
        &self,
        connection: &mut Connection,
    ) -> Result<T, Error> {
        if TypeId::of::<T>() == TypeId::of::<()>() {
            self.run(connection).await?;
            return serde_json::from_value(Value::Null).map_err(|error| Error {
                message: error.to_string(),
            });
        }
        self.query(connection).await
    }

    /// Runs the command and decodes the reply. Bulk strings decode as
    /// strings, integers as numbers, nil as `None`, and arrays as tuples or
    /// vectors.
    pub async fn query<T: DeserializeOwned>(
        &self,
        connection: &mut Connection,
    ) -> Result<T, Error> {
        let reply = self.run(connection).await?;
        serde_json::from_value(reply).map_err(|error| Error {
            message: format!("reply does not fit the target type: {error}"),
        })
    }

    /// Runs the command and ignores the reply.
    pub async fn execute(&self, connection: &mut Connection) -> Result<(), Error> {
        self.run(connection).await.map(drop)
    }

    async fn run(&self, connection: &mut Connection) -> Result<Value, Error> {
        let call = || Call::Cache {
            command: self.name.to_ascii_uppercase(),
            args: self.args.clone(),
        };
        let connection = connection.inner.clone();
        let live = move || async move {
            let Some(mut inner) = connection else {
                return Err(json!("connection is not open"));
            };
            let mut command = redis::cmd(&self.name);
            for arg in &self.args {
                match arg {
                    Value::String(text) => command.arg(text),
                    other => command.arg(other.to_string()),
                };
            }
            let reply: redis::Value = command
                .query_async(&mut inner)
                .await
                .map_err(|error| json!(error.to_string()))?;
            reply_json(reply)
        };
        mode::effect(call, live).await.map_err(Error::from_hook)
    }
}

/// A command argument.
pub struct Arg(Value);

impl From<&str> for Arg {
    fn from(value: &str) -> Arg {
        Arg(json!(value))
    }
}

impl From<String> for Arg {
    fn from(value: String) -> Arg {
        Arg(json!(value))
    }
}

impl From<&String> for Arg {
    fn from(value: &String) -> Arg {
        Arg(json!(value))
    }
}

impl From<i64> for Arg {
    fn from(value: i64) -> Arg {
        Arg(json!(value))
    }
}

impl From<u64> for Arg {
    fn from(value: u64) -> Arg {
        Arg(json!(value))
    }
}

impl From<i32> for Arg {
    fn from(value: i32) -> Arg {
        Arg(json!(value))
    }
}

fn reply_json(reply: redis::Value) -> Result<Value, Value> {
    Ok(match reply {
        redis::Value::Nil => Value::Null,
        redis::Value::Int(number) => json!(number),
        redis::Value::Double(number) => json!(number),
        redis::Value::Boolean(flag) => json!(flag),
        redis::Value::Okay => json!("OK"),
        redis::Value::SimpleString(text) => json!(text),
        redis::Value::BulkString(bytes) => match String::from_utf8(bytes) {
            Ok(text) => json!(text),
            Err(error) => json!(hex::encode(error.into_bytes())),
        },
        redis::Value::Array(items) | redis::Value::Set(items) => Value::Array(
            items
                .into_iter()
                .map(reply_json)
                .collect::<Result<_, _>>()?,
        ),
        redis::Value::Map(pairs) => Value::Array(
            pairs
                .into_iter()
                .map(|(key, value)| Ok(json!([reply_json(key)?, reply_json(value)?])))
                .collect::<Result<_, Value>>()?,
        ),
        redis::Value::ServerError(error) => return Err(json!(format!("{error:?}"))),
        other => json!(format!("{other:?}")),
    })
}
