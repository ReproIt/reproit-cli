//! Recorded rows over the Postgres wire protocol. A driver builds its row
//! type only from the wire protocol, and app code decodes rows with the
//! traits of the driver. So replay serves the recorded rows to one
//! connection from a server in the app. It answers the messages of one
//! query, and the catalog queries that a driver sends first for a type OID
//! that it does not know, from the recorded types (`types`). Each driver
//! asks its own catalog queries, so its adapter answers them (`Catalog`).
//! Each value is made from its recorded JSON in the binary format, as a
//! live server sends it, so the app decodes the same values in record and
//! replay.
//!
//! The replay sandbox allows only Unix sockets in the replay directory, so
//! the server listens on a Unix socket there. On Windows the server listens
//! on loopback, which the `AppContainer` sandbox blocks, so on Windows these
//! rows replay only without the sandbox.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::types::PgTypes;
use crate::value::{self, OID};

pub use listener::{Endpoint, Listener, bind as listen};

/// The client sends only short messages: the startup and the statements.
const CLIENT_MESSAGE_BYTES: usize = 64 << 10;

/// One value of a catalog row: its bytes, or `None` for NULL.
pub type Cell = Option<Vec<u8>>;

/// The catalog queries of one driver. The server answers each other
/// statement with the recorded rows.
pub trait Catalog {
    type Query: Copy;

    /// The catalog query that a statement asks, or `None` for the rows.
    fn query(&self, sql: &str) -> Option<Self::Query>;

    /// The columns of a catalog query, as the driver decodes them.
    fn columns(&self, query: Self::Query) -> &'static [(&'static str, u32)];

    /// The rows of a catalog query for one type OID, from the recorded types.
    fn rows(&self, query: Self::Query, types: &PgTypes, oid: u32) -> Vec<Vec<Cell>>;
}

/// One result column.
struct Field<'a> {
    name: &'a str,
    oid: u32,
}

/// What the server answers: the recorded rows and the recorded types.
pub struct Answers<'a, C> {
    description: Vec<u8>,
    rows: Vec<Vec<u8>>,
    types: PgTypes,
    catalog: &'a C,
}

impl<'a, C: Catalog> Answers<'a, C> {
    /// The answers for the recorded rows of a result, with its recorded
    /// `fields` and `types`.
    pub fn new(result: &Value, catalog: &'a C) -> Result<Self, String> {
        let recorded = result["rows"].as_array().map_or(&[][..], Vec::as_slice);
        let fields = fields(&result["fields"])?;
        let types = PgTypes::parse(&result["types"])?;
        let columns: Vec<_> = fields.iter().map(|f| (f.name, f.oid)).collect();
        let rows = recorded.iter().map(|row| data_row(&fields, &types, row));
        Ok(Answers {
            description: row_description(&columns)?,
            rows: rows.collect::<Result<_, _>>()?,
            types,
            catalog,
        })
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

fn data_row(fields: &[Field<'_>], types: &PgTypes, row: &Value) -> Result<Vec<u8>, String> {
    let mut body = count(fields.len())?.to_vec();
    for Field { name, oid } in fields {
        let value = row
            .get(*name)
            .ok_or_else(|| format!("column {name}: not in the recorded row"))?;
        let cell = value::write_cell(*oid, types, value, &mut body);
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

/// The prepared statements: a catalog query, or `None` for the rows.
type Statements<Q> = HashMap<String, Option<Q>>;

/// The statement of a Bind message, and the OID that a catalog query takes.
fn bind<Q: Copy>(
    mut body: Body<'_>,
    statements: &Statements<Q>,
) -> Result<(Option<Q>, u32), String> {
    body.c_str()?; // the portal
    let name = body.c_str()?;
    let statement = statements.get(name).copied();
    let statement = statement.ok_or_else(|| format!("unknown statement {name}"))?;
    let formats = usize::try_from(body.i16()?).map_err(|e| e.to_string())?;
    body.take(formats * 2)?;
    let oid = match (statement, body.i16()?) {
        (None, _) | (_, 0) => [0; 4],
        _ => match body.take(4)? {
            [0, 0, 0, 4] => body.take(4)?.try_into().unwrap_or_default(),
            _ => return Err("the parameter of a catalog query is not an OID".into()),
        },
    };
    Ok((statement, u32::from_be_bytes(oid)))
}

/// Answers the messages of one query with its rows, the catalog queries
/// that the driver sends first, and then the close.
pub async fn serve<S, C>(mut socket: S, answers: &Answers<'_, C>) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
    C: Catalog,
{
    let io = |e: std::io::Error| e.to_string();
    let length = socket.read_i32().await.map_err(io)?;
    read_body(&mut socket, length).await?; // the startup message
    let mut out = Vec::new();
    message(&mut out, b'R', &0_i32.to_be_bytes())?; // authentication ok
    message(&mut out, b'Z', b"I")?;
    socket.write_all(&out).await.map_err(io)?;
    let mut statements = HashMap::new();
    let mut portal = (None, 0);
    loop {
        let tag = socket.read_u8().await.map_err(io)?;
        let length = socket.read_i32().await.map_err(io)?;
        let body = read_body(&mut socket, length).await?;
        let mut r = Body(&body);
        out.clear();
        match tag {
            b'P' => {
                let name = r.c_str()?.to_owned();
                // Statements are few: a driver prepares each catalog query once.
                if statements.len() == 8 {
                    return Err("too many statements".into());
                }
                statements.insert(name, answers.catalog.query(r.c_str()?));
                message(&mut out, b'1', &[])?;
            }
            b'D' => describe(&mut out, r, &statements, answers)?,
            b'B' => {
                portal = bind(r, &statements)?;
                message(&mut out, b'2', &[])?;
            }
            b'E' => {
                let rows = match portal {
                    (None, _) => answers.rows.clone(),
                    (Some(query), oid) => {
                        let rows = answers.catalog.rows(query, &answers.types, oid);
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
fn describe<C: Catalog>(
    out: &mut Vec<u8>,
    mut body: Body<'_>,
    statements: &Statements<C::Query>,
    answers: &Answers<'_, C>,
) -> Result<(), String> {
    body.take(1)?; // 'S', a statement
    let name = body.c_str()?;
    let statement = statements.get(name).copied();
    let (parameters, description) = match statement {
        None => return Err(format!("unknown statement {name}")),
        Some(None) => (vec![0, 0], answers.description.clone()),
        Some(Some(query)) => (
            [&[0, 1][..], &OID.to_be_bytes()].concat(),
            row_description(answers.catalog.columns(query))?,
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

    use tokio::net::{UnixListener, UnixStream};

    /// Socket names tried before a bind gives up: a name from a process
    /// that ended without removing it is taken.
    const NAMES_TRIED: usize = 64;
    static NEXT: AtomicU16 = AtomicU16::new(1);

    /// Where the client connects: the socket directory and the port, as
    /// libpq names a socket `<dir>/.s.PGSQL.<port>`.
    #[derive(Clone, Debug)]
    pub struct Endpoint {
        pub dir: PathBuf,
        pub port: u16,
    }

    /// A Unix socket that is removed when the exchange ends.
    pub struct Listener {
        inner: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        pub async fn accept(&self) -> io::Result<UnixStream> {
            Ok(self.inner.accept().await?.0)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// A socket in `dir`. The port is what makes the name unique among the
    /// queries of the process.
    pub fn bind(dir: &Path) -> io::Result<(Listener, Endpoint)> {
        let mut last = io::Error::other("no socket name");
        for _ in 0..NAMES_TRIED {
            let port = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
            let path = dir.join(format!(".s.PGSQL.{port}"));
            match UnixListener::bind(&path) {
                Ok(inner) => {
                    let dir = dir.to_owned();
                    return Ok((Listener { inner, path }, Endpoint { dir, port }));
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

    use tokio::net::{TcpListener, TcpStream};

    /// Where the client connects: a port on 127.0.0.1.
    #[derive(Clone, Debug)]
    pub struct Endpoint {
        pub port: u16,
    }

    pub struct Listener(TcpListener);

    impl Listener {
        pub async fn accept(&self) -> io::Result<TcpStream> {
            Ok(self.0.accept().await?.0)
        }
    }

    pub fn bind(_: &Path) -> io::Result<(Listener, Endpoint)> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        Ok((Listener(listener), Endpoint { port }))
    }
}
