//! Recorded rows as real `sqlx` rows. `sqlx` builds a `PgRow` only from the
//! Postgres wire protocol, and app code decodes rows with `sqlx` traits
//! (`FromRow`, tuples, `Row::get`). So replay serves the recorded rows to one
//! `PgConnection` from a server in the app that answers only the messages of
//! one query. `sqlx` encodes each value from its recorded JSON and type OID
//! in the binary format, as a live server sends it, so the app decodes the
//! same values in record and replay.
//!
//! The replay sandbox allows only Unix sockets in the replay directory, so
//! the server listens on a Unix socket there. Windows has no Unix socket in
//! `sqlx`: there the server listens on loopback, which the `AppContainer`
//! sandbox blocks, so on Windows these rows replay only without the sandbox.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx::encode::IsNull;
use sqlx::postgres::{PgArgumentBuffer, PgConnection, PgRow, PgSslMode};
use sqlx::{ConnectOptions, Connection, Encode, Postgres};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Connect, one query, and close.
const EXCHANGE_TIME: Duration = Duration::from_secs(10);
/// The client sends only short messages: the startup and one statement.
const CLIENT_MESSAGE_BYTES: usize = 64 << 10;
/// The server ignores the text.
const SQL: &str = "SELECT 'reproit replay'";

// The type OIDs that `row_json` records.
const BOOL: u32 = 16;
const NAME: u32 = 19;
const INT8: u32 = 20;
const INT2: u32 = 21;
const INT4: u32 = 23;
const TEXT: u32 = 25;
const JSON: u32 = 114;
const FLOAT4: u32 = 700;
const FLOAT8: u32 = 701;
const BPCHAR: u32 = 1042;
const VARCHAR: u32 = 1043;
const TIMESTAMPTZ: u32 = 1184;
const UUID: u32 = 2950;
const JSONB: u32 = 3802;

/// One result column.
struct Field<'a> {
    name: &'a str,
    oid: u32,
}

/// The rows of a recorded result, as `PgRow`s. On Unix the server socket
/// goes in `dir`, the replay directory.
pub(super) async fn rows(result: &Value, dir: &Path) -> Result<Vec<PgRow>, String> {
    let recorded = result["rows"].as_array().map_or(&[][..], Vec::as_slice);
    if recorded.is_empty() {
        return Ok(Vec::new());
    }
    let fields = fields(&result["fields"])?;
    let description = row_description(&fields)?;
    let data: Vec<Vec<u8>> = recorded
        .iter()
        .map(|row| data_row(&fields, row))
        .collect::<Result<_, _>>()?;
    let failed = |error: &dyn std::fmt::Display| format!("replay rows: {error}");
    let (listener, options) = listener::bind(dir).map_err(|e| failed(&e))?;
    let server = async {
        let socket = listener.accept().await.map_err(|e| failed(&e))?;
        serve(socket, &description, &data)
            .await
            .map_err(|e| failed(&e))
    };
    let client = async {
        let options = options
            .username("reproit")
            .ssl_mode(PgSslMode::Disable)
            .disable_statement_logging();
        let mut connection = PgConnection::connect_with(&options)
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

fn fields(value: &Value) -> Result<Vec<Field<'_>>, String> {
    let missing = || {
        "the capture has no column types (fields) for its rows: \
         record it again with this SDK"
            .to_owned()
    };
    let mut names = HashSet::new();
    let items = value.as_array().ok_or_else(missing)?;
    items
        .iter()
        .map(|item| {
            let name = item["name"].as_str().filter(|n| !n.contains('\0'));
            let oid = item["dataTypeID"]
                .as_u64()
                .and_then(|o| u32::try_from(o).ok());
            let (Some(name), Some(oid)) = (name, oid) else {
                return Err(missing());
            };
            // The recorded row is an object, so it kept one of the values.
            if !names.insert(name) {
                return Err(format!(
                    "two columns are named {name}, and the capture keeps one value: \
                     give each column its own name with AS"
                ));
            }
            Ok(Field { name, oid })
        })
        .collect()
}

fn row_description(fields: &[Field<'_>]) -> Result<Vec<u8>, String> {
    let mut body = count(fields.len())?.to_vec();
    for field in fields {
        body.extend(field.name.as_bytes());
        body.push(0);
        body.extend(0_u32.to_be_bytes()); // no table
        body.extend(0_i16.to_be_bytes()); // no column number
        body.extend(field.oid.to_be_bytes());
        body.extend((-1_i16).to_be_bytes()); // size
        body.extend((-1_i32).to_be_bytes()); // type modifier
        body.extend(1_i16.to_be_bytes()); // binary format
    }
    Ok(body)
}

fn data_row(fields: &[Field<'_>], row: &Value) -> Result<Vec<u8>, String> {
    let mut body = count(fields.len())?.to_vec();
    for field in fields {
        let name = field.name;
        let value = row
            .get(name)
            .ok_or_else(|| format!("column {name}: not in the recorded row"))?;
        match cell(field.oid, value).map_err(|e| format!("column {name}: {e}"))? {
            None => body.extend((-1_i32).to_be_bytes()),
            Some(bytes) => {
                let length = i32::try_from(bytes.len()).map_err(|e| e.to_string())?;
                body.extend(length.to_be_bytes());
                body.extend(bytes);
            }
        }
    }
    Ok(body)
}

fn count(length: usize) -> Result<[u8; 2], String> {
    let count = i16::try_from(length).map_err(|_| format!("{length} columns"))?;
    Ok(count.to_be_bytes())
}

/// One value in the binary format of its type. `None` is NULL.
fn cell(oid: u32, value: &Value) -> Result<Option<Vec<u8>>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let text = || value.as_str().ok_or_else(|| format!("{value} is not text"));
    let bytes = match oid {
        BOOL => encoded::<bool>(value)?,
        INT2 => encoded::<i16>(value)?,
        INT4 => encoded::<i32>(value)?,
        INT8 => encoded::<i64>(value)?,
        FLOAT4 => encoded::<f32>(value)?,
        FLOAT8 => encoded::<f64>(value)?,
        TEXT | VARCHAR | NAME | BPCHAR => encoded::<String>(value)?,
        TIMESTAMPTZ => {
            let time = DateTime::parse_from_rfc3339(text()?).map_err(|e| e.to_string())?;
            encode(&time.with_timezone(&Utc))?
        }
        UUID => encode(&uuid::Uuid::parse_str(text()?).map_err(|e| e.to_string())?)?,
        JSON => value.to_string().into_bytes(),
        // The binary jsonb format is a version byte, 1, and the text.
        JSONB => [&[1][..], value.to_string().as_bytes()].concat(),
        other => return Err(format!("type OID {other} is not supported")),
    };
    Ok(Some(bytes))
}

fn encoded<T>(value: &Value) -> Result<Vec<u8>, String>
where
    T: DeserializeOwned + for<'q> Encode<'q, Postgres>,
{
    encode(&T::deserialize(value).map_err(|e| e.to_string())?)
}

fn encode<T: for<'q> Encode<'q, Postgres>>(value: &T) -> Result<Vec<u8>, String> {
    let mut buffer = PgArgumentBuffer::default();
    match value
        .encode_by_ref(&mut buffer)
        .map_err(|e| e.to_string())?
    {
        IsNull::No => Ok(buffer.to_vec()),
        IsNull::Yes => Err("encodes as NULL".into()),
    }
}

/// Answers the messages of `sqlx::query(..).fetch_all` and then `close`.
async fn serve<S>(mut socket: S, description: &[u8], rows: &[Vec<u8>]) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let length = socket.read_i32().await?;
    read_body(&mut socket, length).await?; // the startup message
    let mut out = Vec::new();
    message(&mut out, b'R', &0_i32.to_be_bytes())?; // authentication ok
    message(&mut out, b'Z', b"I")?;
    socket.write_all(&out).await?;
    loop {
        let tag = socket.read_u8().await?;
        let length = socket.read_i32().await?;
        read_body(&mut socket, length).await?;
        out.clear();
        match tag {
            b'P' => message(&mut out, b'1', &[])?,
            b'D' => {
                message(&mut out, b't', &0_i16.to_be_bytes())?;
                message(&mut out, b'T', description)?;
            }
            b'B' => message(&mut out, b'2', &[])?,
            b'E' => {
                for row in rows {
                    message(&mut out, b'D', row)?;
                }
                message(
                    &mut out,
                    b'C',
                    format!("SELECT {}\0", rows.len()).as_bytes(),
                )?;
            }
            b'C' => message(&mut out, b'3', &[])?,
            b'S' => message(&mut out, b'Z', b"I")?,
            b'H' => {}
            b'X' => return Ok(()),
            other => {
                let unexpected = format!("unexpected message {}", char::from(other));
                return Err(io::Error::new(io::ErrorKind::InvalidData, unexpected));
            }
        }
        socket.write_all(&out).await?;
    }
}

async fn read_body(socket: &mut (impl AsyncRead + Unpin), length: i32) -> io::Result<()> {
    let size = usize::try_from(length).ok().and_then(|n| n.checked_sub(4));
    let size = size.filter(|size| *size <= CLIENT_MESSAGE_BYTES);
    let size = size.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "message size"))?;
    socket.read_exact(&mut vec![0; size]).await.map(drop)
}

fn message(out: &mut Vec<u8>, tag: u8, body: &[u8]) -> io::Result<()> {
    let length = i32::try_from(body.len() + 4)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "message too large"))?;
    out.push(tag);
    out.extend(length.to_be_bytes());
    out.extend(body);
    Ok(())
}

#[cfg(unix)]
mod listener {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU16, Ordering};

    use sqlx::postgres::PgConnectOptions;
    use tokio::net::{UnixListener, UnixStream};

    /// Socket names tried before a bind gives up: a name from a process
    /// that ended without removing it is taken.
    const NAMES_TRIED: usize = 64;
    static NEXT: AtomicU16 = AtomicU16::new(1);

    /// A Unix socket that is removed when the exchange ends.
    pub(super) struct Listener {
        inner: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        pub(super) async fn accept(&self) -> io::Result<UnixStream> {
            Ok(self.inner.accept().await?.0)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// `sqlx` names the socket `<dir>/.s.PGSQL.<port>`, so the port is
    /// what makes the name unique among the queries of the process.
    pub(super) fn bind(dir: &Path) -> io::Result<(Listener, PgConnectOptions)> {
        let mut last = io::Error::other("no socket name");
        for _ in 0..NAMES_TRIED {
            let port = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
            let path = dir.join(format!(".s.PGSQL.{port}"));
            match UnixListener::bind(&path) {
                Ok(inner) => {
                    let options = PgConnectOptions::new_without_pgpass()
                        .socket(dir)
                        .port(port);
                    return Ok((Listener { inner, path }, options));
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => last = error,
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }
}

#[cfg(not(unix))]
mod listener {
    use std::io;
    use std::net::Ipv4Addr;
    use std::path::Path;

    use sqlx::postgres::PgConnectOptions;
    use tokio::net::{TcpListener, TcpStream};

    pub(super) struct Listener(TcpListener);

    impl Listener {
        pub(super) async fn accept(&self) -> io::Result<TcpStream> {
            Ok(self.0.accept().await?.0)
        }
    }

    pub(super) fn bind(_: &Path) -> io::Result<(Listener, PgConnectOptions)> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(port);
        Ok((Listener(listener), options))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::Row;

    use super::*;

    fn field(name: &str, oid: u32) -> Value {
        json!({ "name": name, "dataTypeID": oid })
    }

    #[derive(sqlx::FromRow, Debug, PartialEq)]
    struct Todo {
        id: i64,
        title: String,
        owner: Option<i32>,
    }

    #[tokio::test]
    async fn recorded_rows_decode_as_tuples_structs_and_by_index_and_name() {
        // The JSON object keeps no column order: `fields` gives it.
        let result = json!({
            "rows": [{"title": "a", "id": 1, "owner": 7}, {"title": "b", "id": 2, "owner": null}],
            "fields": [field("id", INT8), field("title", TEXT), field("owner", INT4)],
        });
        let dir = tempfile::tempdir().unwrap();
        let rows = rows(&result, dir.path()).await.unwrap();
        // The socket is gone when the exchange ends.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let tuples: Vec<(i64, String, Option<i32>)> = rows
            .iter()
            .map(|r| sqlx::FromRow::from_row(r).unwrap())
            .collect();
        assert_eq!(tuples, [(1, "a".into(), Some(7)), (2, "b".into(), None)]);
        let todo: Todo = sqlx::FromRow::from_row(&rows[1]).unwrap();
        let expected = Todo {
            id: 2,
            title: "b".into(),
            owner: None,
        };
        assert_eq!(todo, expected);
        assert_eq!(rows[0].get::<String, _>(1), "a");
        assert_eq!(rows[0].try_get::<Option<i32>, _>("owner").unwrap(), Some(7));
        // As against a live server: the wrong width is a decode error.
        assert!(rows[0].try_get::<i32, _>("id").is_err());
    }

    #[tokio::test]
    async fn every_recorded_type_decodes() {
        let names = ["b", "s", "i", "f", "d", "t", "u", "j", "jb", "v", "c", "n"];
        let oids = [
            BOOL,
            INT2,
            INT4,
            FLOAT4,
            FLOAT8,
            TIMESTAMPTZ,
            UUID,
            JSON,
            JSONB,
        ];
        let oids = oids.into_iter().chain([VARCHAR, BPCHAR, NAME]);
        let fields: Vec<Value> = names.iter().zip(oids).map(|(n, o)| field(n, o)).collect();
        let time = "2026-01-02T03:04:05.123456+00:00";
        let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
        let row = json!({"b": true, "s": -3, "i": 70_000, "f": 1.5, "d": 2.25, "t": time,
            "u": uuid, "j": {"a": [1]}, "jb": {"b": 2}, "v": "x", "c": "y  ", "n": "z"});
        let dir = tempfile::tempdir().unwrap();
        let rows = rows(&json!({ "rows": [row], "fields": fields }), dir.path())
            .await
            .unwrap();
        let row = &rows[0];
        assert!(row.get::<bool, _>("b"));
        assert_eq!(row.get::<i16, _>("s"), -3);
        assert_eq!(row.get::<i32, _>("i"), 70_000);
        assert!((row.get::<f32, _>("f") - 1.5).abs() < f32::EPSILON);
        assert!((row.get::<f64, _>("d") - 2.25).abs() < f64::EPSILON);
        let at: DateTime<Utc> = row.get("t");
        assert_eq!(at.to_rfc3339(), time);
        assert_eq!(row.get::<uuid::Uuid, _>("u").to_string(), uuid);
        assert_eq!(row.get::<Value, _>("j"), json!({"a": [1]}));
        assert_eq!(
            row.get::<sqlx::types::Json<Value>, _>("jb").0,
            json!({"b": 2})
        );
        let texts: Vec<String> = ["v", "c", "n"].iter().map(|n| row.get(*n)).collect();
        assert_eq!(texts, ["x", "y  ", "z"]);
    }

    #[tokio::test]
    async fn rows_that_cannot_replay_fail_with_the_reason() {
        let row = json!({"id": 1});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let error = |result: Value| async move { rows(&result, path).await.unwrap_err() };
        let no_fields = error(json!({ "rows": [row] })).await;
        assert!(no_fields.contains("no column types"), "{no_fields}");
        let fields = [field("id", INT8), field("id", INT8)];
        let twice = error(json!({ "rows": [row], "fields": fields })).await;
        assert!(twice.contains("two columns are named id"), "{twice}");
        let fields = [field("id", INT2)];
        let wide = error(json!({ "rows": [{"id": 70_000}], "fields": fields })).await;
        assert!(wide.starts_with("column id: "), "{wide}");
        let fields = [field("id", 1_700)];
        let numeric = error(json!({ "rows": [row], "fields": fields })).await;
        assert!(
            numeric.contains("type OID 1700 is not supported"),
            "{numeric}"
        );
        // No rows need no fields and no connection.
        assert!(
            rows(&json!({ "rows": [] }), dir.path())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
