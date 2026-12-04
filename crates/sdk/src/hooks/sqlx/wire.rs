//! Recorded rows as real `sqlx` rows. `sqlx` builds a `PgRow` only from the
//! Postgres wire protocol, and app code decodes rows with `sqlx` traits
//! (`FromRow`, tuples, `Row::get`). So replay serves the recorded rows to one
//! `PgConnection` from a server in the app. It answers the messages of one
//! query, and the catalog queries that `sqlx` sends first for a type OID
//! that it does not know, from the recorded types (`pg_types`). Each value
//! is made from its recorded JSON in the binary format, as a live server
//! sends it, so the app decodes the same values in record and replay.
//!
//! The replay sandbox allows only Unix sockets in the replay directory, so
//! the server listens on a Unix socket there. Windows has no Unix socket in
//! `sqlx`: there the server listens on loopback, which the `AppContainer`
//! sandbox blocks, so on Windows these rows replay only without the sandbox.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use reproit_engine::pg_value::{self, CHAR, NAME, OID, TEXT};
use serde_json::Value;
use sqlx::postgres::{PgConnection, PgRow, PgSslMode};
use sqlx::{ConnectOptions, Connection};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::pg_types::{PgKind, PgTypes};

/// Connect, the catalog queries, one query, and close.
const EXCHANGE_TIME: Duration = Duration::from_secs(10);
/// The client sends only short messages: the startup and the statements.
const CLIENT_MESSAGE_BYTES: usize = 64 << 10;
/// The server answers each other query with the recorded rows.
const SQL: &str = "SELECT 'reproit replay'";

type Cell = Option<Vec<u8>>;

/// One result column.
struct Field<'a> {
    name: &'a str,
    oid: u32,
}

/// What a prepared statement asks: the recorded rows, or one of the catalog
/// queries that `sqlx` sends to learn a type.
#[derive(Clone, Copy, Debug)]
enum Statement {
    Rows,
    Type,
    Labels,
    Attributes,
    Subtype,
}

impl Statement {
    fn of(sql: &str) -> Statement {
        let catalog = [
            ("pg_catalog.pg_type", Statement::Type),
            ("pg_catalog.pg_enum", Statement::Labels),
            ("pg_catalog.pg_attribute", Statement::Attributes),
            ("pg_catalog.pg_range", Statement::Subtype),
        ];
        let found = catalog.into_iter().find(|(table, _)| sql.contains(table));
        found.map_or(Statement::Rows, |(_, statement)| statement)
    }

    /// The columns of a catalog query, as `sqlx` decodes them.
    fn columns(self) -> &'static [(&'static str, u32)] {
        match self {
            Statement::Rows => &[],
            Statement::Type => &[
                ("oid", TEXT),
                ("typtype", CHAR),
                ("typcategory", CHAR),
                ("typrelid", OID),
                ("typelem", OID),
                ("typbasetype", OID),
            ],
            Statement::Labels => &[("enumlabel", TEXT)],
            Statement::Attributes => &[("attname", NAME), ("atttypid", OID)],
            Statement::Subtype => &[("rngsubtype", OID)],
        }
    }
}

/// What the server answers: the recorded rows and the recorded types.
struct Answers<'a> {
    description: Vec<u8>,
    rows: Vec<Vec<u8>>,
    catalog: &'a PgTypes,
}

impl Answers<'_> {
    /// The rows of a catalog query for one OID, from the recorded type.
    fn catalog(&self, statement: Statement, oid: u32) -> Vec<Vec<Cell>> {
        let Some(ty) = self.catalog.get(oid) else {
            return Vec::new();
        };
        let id = |oid: u32| Some(oid.to_be_bytes().to_vec());
        let text = |text: &str| Some(text.as_bytes().to_vec());
        match (statement, &ty.kind) {
            (Statement::Type, kind) => {
                // A composite type stands for its own table: its OID.
                let (kind, category, relation, element, base) = match kind {
                    PgKind::Simple => (b'b', b'U', 0, 0, 0),
                    PgKind::Enum { .. } => (b'e', b'E', 0, 0, 0),
                    PgKind::Array { element } => (b'b', b'A', 0, *element, 0),
                    PgKind::Range { .. } => (b'r', b'R', 0, 0, 0),
                    PgKind::Multirange { .. } => (b'm', b'R', 0, 0, 0),
                    PgKind::Composite { .. } => (b'c', b'C', oid, 0, 0),
                    PgKind::Domain { base } => (b'd', b'U', 0, 0, *base),
                };
                let (kind, category) = (Some(vec![kind]), Some(vec![category]));
                let ids = [relation, element, base].map(id);
                vec![
                    [text(&ty.name), kind, category]
                        .into_iter()
                        .chain(ids)
                        .collect(),
                ]
            }
            (Statement::Labels, PgKind::Enum { labels }) => {
                labels.iter().map(|label| vec![text(label)]).collect()
            }
            (Statement::Attributes, PgKind::Composite { fields }) => {
                let field = |(name, oid): &(String, u32)| vec![text(name), id(*oid)];
                fields.iter().map(field).collect()
            }
            (Statement::Subtype, PgKind::Range { subtype }) => vec![vec![id(*subtype)]],
            _ => Vec::new(),
        }
    }
}

/// The rows of a recorded result, as `PgRow`s. On Unix the server socket
/// goes in `dir`, the replay directory.
pub(super) async fn rows(result: &Value, dir: &Path) -> Result<Vec<PgRow>, String> {
    let recorded = result["rows"].as_array().map_or(&[][..], Vec::as_slice);
    if recorded.is_empty() {
        return Ok(Vec::new());
    }
    let fields = fields(&result["fields"])?;
    let catalog = PgTypes::parse(&result["types"])?;
    let columns: Vec<_> = fields.iter().map(|f| (f.name, f.oid)).collect();
    let rows = recorded.iter().map(|row| data_row(&fields, &catalog, row));
    let answers = Answers {
        description: row_description(&columns)?,
        rows: rows.collect::<Result<_, _>>()?,
        catalog: &catalog,
    };
    let failed = |error: &dyn std::fmt::Display| format!("replay rows: {error}");
    let (listener, options) = listener::bind(dir).map_err(|e| failed(&e))?;
    let server = async {
        let socket = listener.accept().await.map_err(|e| failed(&e))?;
        serve(socket, &answers).await.map_err(|e| failed(&e))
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

fn row_description(columns: &[(&str, u32)]) -> Result<Vec<u8>, String> {
    let mut body = count(columns.len())?.to_vec();
    for (name, oid) in columns {
        body.extend(name.as_bytes());
        body.push(0);
        body.extend(0_u32.to_be_bytes()); // no table
        body.extend(0_i16.to_be_bytes()); // no column number
        body.extend(oid.to_be_bytes());
        body.extend((-1_i16).to_be_bytes()); // size
        body.extend((-1_i32).to_be_bytes()); // type modifier
        body.extend(1_i16.to_be_bytes()); // binary format
    }
    Ok(body)
}

fn data_row(fields: &[Field<'_>], catalog: &PgTypes, row: &Value) -> Result<Vec<u8>, String> {
    let mut body = count(fields.len())?.to_vec();
    for Field { name, oid } in fields {
        let value = row
            .get(*name)
            .ok_or_else(|| format!("column {name}: not in the recorded row"))?;
        let cell = pg_value::write_cell(*oid, catalog, value, &mut body);
        cell.map_err(|e| format!("column {name}: {e}"))?;
    }
    Ok(body)
}

fn catalog_row(cells: &[Cell]) -> Result<Vec<u8>, String> {
    let mut body = count(cells.len())?.to_vec();
    for cell in cells {
        let length = cell.as_ref().map_or(Ok(-1), |c| i32::try_from(c.len()));
        body.extend(length.map_err(|e| e.to_string())?.to_be_bytes());
        body.extend(cell.iter().flatten());
    }
    Ok(body)
}

fn count(length: usize) -> Result<[u8; 2], String> {
    let count = i16::try_from(length).map_err(|_| format!("{length} columns"))?;
    Ok(count.to_be_bytes())
}

/// A client message, read from the front.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        let (head, rest) = self
            .0
            .split_at_checked(length)
            .ok_or("a message is too short")?;
        self.0 = rest;
        Ok(head)
    }

    fn c_str(&mut self) -> Result<&'a str, String> {
        let end = self
            .0
            .iter()
            .position(|b| *b == 0)
            .ok_or("a string has no end")?;
        let text = self.take(end + 1)?;
        std::str::from_utf8(&text[..end]).map_err(|e| e.to_string())
    }

    fn i16(&mut self) -> Result<i16, String> {
        Ok(i16::from_be_bytes(
            self.take(2)?.try_into().unwrap_or_default(),
        ))
    }
}

/// The statement of a Bind message, and the OID that a catalog query takes.
fn bind(
    mut body: Body<'_>,
    statements: &HashMap<String, Statement>,
) -> Result<(Statement, u32), String> {
    body.c_str()?; // the portal
    let name = body.c_str()?;
    let statement = statements.get(name).copied();
    let statement = statement.ok_or_else(|| format!("unknown statement {name}"))?;
    let formats = usize::try_from(body.i16()?).map_err(|e| e.to_string())?;
    body.take(formats * 2)?;
    let oid = match (statement, body.i16()?) {
        (Statement::Rows, _) | (_, 0) => [0; 4],
        _ => match body.take(4)? {
            [0, 0, 0, 4] => body.take(4)?.try_into().unwrap_or_default(),
            _ => return Err("the parameter of a catalog query is not an OID".into()),
        },
    };
    Ok((statement, u32::from_be_bytes(oid)))
}

/// Answers the messages of `sqlx::query(..).fetch_all`, the catalog queries
/// it sends first, and then `close`.
async fn serve<S>(mut socket: S, answers: &Answers<'_>) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let io = |e: std::io::Error| e.to_string();
    let length = socket.read_i32().await.map_err(io)?;
    read_body(&mut socket, length).await?; // the startup message
    let mut out = Vec::new();
    message(&mut out, b'R', &0_i32.to_be_bytes())?; // authentication ok
    message(&mut out, b'Z', b"I")?;
    socket.write_all(&out).await.map_err(io)?;
    let mut statements = HashMap::new();
    let mut portal = (Statement::Rows, 0);
    loop {
        let tag = socket.read_u8().await.map_err(io)?;
        let length = socket.read_i32().await.map_err(io)?;
        let body = read_body(&mut socket, length).await?;
        let mut r = Body(&body);
        out.clear();
        match tag {
            b'P' => {
                let name = r.c_str()?.to_owned();
                // Statements are few: `sqlx` prepares each catalog query once.
                if statements.len() == 8 {
                    return Err("too many statements".into());
                }
                statements.insert(name, Statement::of(r.c_str()?));
                message(&mut out, b'1', &[])?;
            }
            b'D' => describe(&mut out, r, &statements, answers)?,
            b'B' => {
                portal = bind(r, &statements)?;
                message(&mut out, b'2', &[])?;
            }
            b'E' => {
                let rows = match portal {
                    (Statement::Rows, _) => answers.rows.clone(),
                    (statement, oid) => {
                        let rows = answers.catalog(statement, oid);
                        rows.iter()
                            .map(|r| catalog_row(r))
                            .collect::<Result<_, _>>()?
                    }
                };
                for row in &rows {
                    message(&mut out, b'D', row)?;
                }
                let tag = format!("SELECT {}\0", rows.len());
                message(&mut out, b'C', tag.as_bytes())?;
            }
            b'C' => message(&mut out, b'3', &[])?,
            b'S' => message(&mut out, b'Z', b"I")?,
            b'H' => {}
            b'X' => return Ok(()),
            other => return Err(format!("unexpected message {}", char::from(other))),
        }
        socket.write_all(&out).await.map_err(io)?;
    }
}

/// The parameter types and the columns of a statement.
fn describe(
    out: &mut Vec<u8>,
    mut body: Body<'_>,
    statements: &HashMap<String, Statement>,
    answers: &Answers<'_>,
) -> Result<(), String> {
    body.take(1)?; // 'S', a statement
    let name = body.c_str()?;
    let statement = statements.get(name).copied();
    let (parameters, description) = match statement {
        None => return Err(format!("unknown statement {name}")),
        Some(Statement::Rows) => (vec![0, 0], answers.description.clone()),
        Some(statement) => (
            [&[0, 1][..], &OID.to_be_bytes()].concat(),
            row_description(statement.columns())?,
        ),
    };
    message(out, b't', &parameters)?;
    message(out, b'T', &description)
}

async fn read_body(socket: &mut (impl AsyncRead + Unpin), length: i32) -> Result<Vec<u8>, String> {
    let size = usize::try_from(length).ok().and_then(|n| n.checked_sub(4));
    let size = size.filter(|size| *size <= CLIENT_MESSAGE_BYTES);
    let mut body = vec![0; size.ok_or("message size")?];
    let read = socket.read_exact(&mut body).await;
    read.map_err(|e| e.to_string())?;
    Ok(body)
}

fn message(out: &mut Vec<u8>, tag: u8, body: &[u8]) -> Result<(), String> {
    let length = i32::try_from(body.len() + 4).map_err(|_| "message too large")?;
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
    use chrono::{DateTime, Utc};
    use serde_json::json;
    use sqlx::Row;

    use super::*;
    use reproit_engine::pg_value::{
        BOOL, BPCHAR, FLOAT4, FLOAT8, INT2, INT4, INT8, JSON, JSONB, NUMERIC, TIMESTAMPTZ, UUID,
        VARCHAR,
    };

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

    #[derive(sqlx::Type, Debug, PartialEq)]
    #[sqlx(type_name = "mood", rename_all = "lowercase")]
    enum Mood {
        Happy,
    }

    #[derive(sqlx::Type, Debug, PartialEq)]
    #[sqlx(type_name = "posint")]
    struct PosInt(i32);

    #[derive(sqlx::Type, Debug, PartialEq)]
    #[sqlx(type_name = "pair")]
    struct Pair {
        m: Mood,
        n: PosInt,
    }

    #[tokio::test]
    async fn recorded_types_answer_the_catalog_queries_of_sqlx() {
        let types = json!([
            {"oid": 16_400, "name": "mood", "kind": "enum", "labels": ["happy"]},
            {"oid": 16_401, "name": "mood[]", "kind": "array", "element": 16_400},
            {"oid": 16_402, "name": "pair", "kind": "composite",
                "fields": [["m", 16_400], ["n", 16_403]]},
            {"oid": 16_403, "name": "posint", "kind": "domain", "base": INT4},
        ]);
        let fields = [field("m", 16_400), field("ms", 16_401), field("p", 16_402)];
        let row = json!({"m": "happy", "ms": ["happy", null], "p": {"m": "happy", "n": 2}});
        let result = json!({ "rows": [row], "fields": fields, "types": types });
        let dir = tempfile::tempdir().unwrap();
        let rows = rows(&result, dir.path()).await.unwrap();
        assert_eq!(rows[0].get::<Mood, _>("m"), Mood::Happy);
        let moods: Vec<Option<Mood>> = rows[0].get("ms");
        assert_eq!(moods, [Some(Mood::Happy), None]);
        let pair = Pair {
            m: Mood::Happy,
            n: PosInt(2),
        };
        assert_eq!(rows[0].get::<Pair, _>("p"), pair);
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
        let fields = [field("id", NUMERIC)];
        let numeric = error(json!({ "rows": [{"id": "1.2.3"}], "fields": fields })).await;
        assert!(
            numeric.contains("1.2.3 is not a decimal number"),
            "{numeric}"
        );
        let fields = [field("id", 3_614)]; // tsvector holds text, so it is not hex
        let other = error(json!({ "rows": [row], "fields": fields })).await;
        assert!(other.contains("type OID 3614 is not supported"), "{other}");
        let fields = [field("id", 1_007)];
        let types = [json!({"oid": 1_007, "name": "integer[]", "kind": "array", "element": INT4})];
        let items = json!([{"id": [1, "x"]}]);
        let array = error(json!({ "rows": items, "fields": fields, "types": types })).await;
        assert!(array.contains("\"x\" is not an integer"), "{array}");
        let types = json!([{"oid": 1_007, "kind": "array"}]);
        let broken = error(json!({ "rows": [row], "fields": fields, "types": types })).await;
        assert!(
            broken.starts_with("the recorded column types: "),
            "{broken}"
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
