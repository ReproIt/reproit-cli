//! Recorded rows as real `sqlx` rows: `sqlx` builds a `MySqlRow` only from
//! the wire protocol, so one `MySqlConnection` reads them from the row
//! server of `reproit_wire_mysql`, on a Unix socket in the replay directory
//! or on loopback on Windows.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use reproit_wire_mysql::{Column, Endpoint, Listener, Reply, serve};
use serde_json::Value;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::{ConnectOptions, Connection};

/// Connect, set up the session, one query, and close.
const EXCHANGE_TIME: Duration = Duration::from_secs(10);
/// The server answers each query with the recorded rows.
const SQL: &str = "SELECT 'reproit replay'";

/// The rows of a recorded result, as `MySqlRow`s. On Unix the server socket
/// goes in `dir`, the replay directory.
pub(super) async fn rows(result: &Value, dir: &Path) -> Result<Vec<MySqlRow>, String> {
    let recorded = result["rows"].as_array().map_or(&[][..], Vec::as_slice);
    if recorded.is_empty() {
        return Ok(Vec::new());
    }
    let failed = |error: &dyn std::fmt::Display| format!("replay rows: {error}");
    let reply = reply(result, recorded).map_err(|e| failed(&e))?;
    let (listener, endpoint) = Listener::bind(dir).map_err(|e| failed(&e))?;
    let server = async { serve(listener, &reply).await.map_err(|e| failed(&e)) };
    let client = async {
        let options = connect_options(&endpoint)
            .username("reproit")
            .ssl_mode(MySqlSslMode::Disabled)
            .disable_statement_logging();
        let mut connection = MySqlConnection::connect_with(&options)
            .await
            .map_err(|e| failed(&e))?;
        let rows = sqlx::query(SQL).fetch_all(&mut connection).await;
        let rows = rows.map_err(|e| failed(&e))?;
        connection.close().await.map_err(|e| failed(&e))?;
        Ok(rows)
    };
    let exchange = async { tokio::try_join!(server, client) };
    match tokio::time::timeout(EXCHANGE_TIME, exchange).await {
        Ok(result) => result.map(|((), rows)| rows),
        Err(_) => Err(failed(&"no answer in time")),
    }
}

/// The recorded rows in the order of `fields`. A row object has one member
/// for each column, so two columns of one name cannot replay.
fn reply(result: &Value, recorded: &[Value]) -> Result<Reply, String> {
    if result.get("fields").is_none() {
        return Err("the result has rows but no fields".into());
    }
    let columns = Column::parse_all(&result["fields"])?;
    let mut names = HashSet::new();
    if let Some(column) = columns.iter().find(|c| !names.insert(c.name.as_str())) {
        return Err(format!("two columns are named {}", column.name));
    }
    let row = |row: &Value| {
        let object = row.as_object().ok_or("a recorded row is not an object")?;
        let cell = |column: &Column| {
            let value = object.get(&column.name).cloned();
            value.ok_or_else(|| format!("a recorded row has no column {}", column.name))
        };
        columns
            .iter()
            .map(cell)
            .collect::<Result<Vec<Value>, String>>()
    };
    let cells = recorded
        .iter()
        .map(row)
        .collect::<Result<Vec<_>, String>>()?;
    Reply::rows(&columns, &cells)
}

fn connect_options(endpoint: &Endpoint) -> MySqlConnectOptions {
    let options = MySqlConnectOptions::new();
    match endpoint {
        Endpoint::Unix(path) => options.socket(path),
        Endpoint::Tcp(port) => options.host("127.0.0.1").port(*port),
    }
}
