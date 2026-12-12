//! Redis. Replaces `redis::Client`, `redis::aio::MultiplexedConnection`, and
//! `redis::cmd(..).query_async`, with the same names and paths.
//!
//! Each command records its name, its arguments, and its reply as JSON. In
//! replay the client opens no connection. In a seeded replay each command
//! runs live on the seeded Redis, and the SDK reports it to the CLI.
//!
//! In replay a command pending at the crash ends with the response timeout of
//! its connection and the error of `redis`, as it does live (decision 265).

use std::any::TypeId;
use std::time::Duration;

use reproit_engine::bridge::{Address, Store};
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
    /// seeded replay the client goes to the bridge of the seeded Redis,
    /// because the app's URL is then a mask.
    pub fn open(url: impl AsRef<str>) -> Result<Client, Error> {
        let opened = match (mode::mode(), mode::seeded()) {
            (mode::Mode::Replay, None) => return Ok(Client { inner: None }),
            (mode::Mode::Replay, Some(seeded)) => {
                // A capture with no Redis call starts no seeded Redis, so its calls
                // come from the recording.
                if !seeded.redis {
                    return Ok(Client { inner: None });
                }
                let address =
                    mode::seeded_address(Store::Redis).map_err(|message| Error { message })?;
                redis::Client::open(match address {
                    #[cfg(unix)]
                    Address::Unix(socket) => redis::ConnectionAddr::Unix(socket),
                    #[cfg(windows)]
                    Address::Tcp(at) => redis::ConnectionAddr::Tcp(at.ip().to_string(), at.port()),
                })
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
        let reply_timeout = response_timeout(&config);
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
        let inner = mode::effect_with(call, live, |_| None, std::future::pending())
            .await
            .map_err(Error::from_hook)?;
        Ok(Connection {
            inner,
            reply_timeout,
        })
    }
}

/// The response timeout of `config`. `redis` has no getter, so this reads
/// its `Debug` form. A form that does not parse gives no timer, so a pending
/// command waits as before and a fix is never `fixed` by mistake.
fn response_timeout(config: &redis::AsyncConnectionConfig) -> Option<Duration> {
    let text = format!("{config:?}");
    let (_, rest) = text.split_once("response_timeout: Some(")?;
    parse_duration(rest.split_once(')')?.0)
}

/// A `Duration` in its `Debug` form, such as `500ms` or `1.5s`.
fn parse_duration(text: &str) -> Option<Duration> {
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (number, unit) = text.split_at(split);
    let digits: u32 = match unit {
        "s" => 9,
        "ms" => 6,
        "\u{b5}s" => 3,
        "ns" => 0,
        _ => return None,
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let places = u32::try_from(fraction.len())
        .ok()
        .filter(|n| *n <= digits)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().ok()?
    };
    let fraction = fraction * 10u64.pow(digits - places);
    let nanos = whole.parse::<u64>().ok()?.checked_mul(10u64.pow(digits))?;
    Some(Duration::from_nanos(nanos.checked_add(fraction)?))
}

#[derive(Clone)]
pub struct Connection {
    inner: Option<redis::aio::MultiplexedConnection>,
    /// The response timeout of the connection, for replay.
    reply_timeout: Option<Duration>,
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
        let reply_timeout = connection.reply_timeout;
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
        // The timer hook asks the CLI whether the timeout ends before the crash.
        let ended = async move {
            let Some(limit) = reply_timeout else {
                return std::future::pending().await;
            };
            crate::time::sleep(limit).await;
            let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
            HookError::Failed(json!(redis::RedisError::from(timed_out).to_string()))
        };
        mode::effect_until(call, live, ended)
            .await
            .map_err(Error::from_hook)
    }
}

/// A command argument.
pub struct Arg(Value);

macro_rules! arg_from {
    ($($source:ty),*) => {$(
        impl From<$source> for Arg {
            fn from(value: $source) -> Arg {
                Arg(json!(value))
            }
        }
    )*};
}

arg_from!(&str, String, &String, i64, u64, i32);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_response_timeout_of_a_config() {
        let config = redis::AsyncConnectionConfig::new();
        assert_eq!(response_timeout(&config), Some(Duration::from_millis(500)));
        for limit in [
            Duration::from_millis(250),
            Duration::from_millis(1_500),
            Duration::from_secs(30),
            Duration::from_micros(10),
            Duration::from_nanos(7),
            Duration::from_nanos(1_000_000_001),
            Duration::from_micros(1_250),
        ] {
            let config = config.clone().set_response_timeout(Some(limit));
            assert_eq!(response_timeout(&config), Some(limit));
        }
        let config = config.set_response_timeout(None);
        assert_eq!(response_timeout(&config), None);
    }

    #[test]
    fn a_duration_that_does_not_parse_gives_no_timer() {
        for text in [
            "",
            "ms",
            "5",
            "5 ms",
            "5h",
            "-1s",
            "1..5s",
            ".5s",
            "1.5ns",
            "1.0000000001s",
        ] {
            assert_eq!(parse_duration(text), None, "{text}");
        }
    }
}
