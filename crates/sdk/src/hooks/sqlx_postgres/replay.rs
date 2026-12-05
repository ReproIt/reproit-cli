//! Recorded rows as real `sqlx` rows. `sqlx` builds a `PgRow` only from the
//! Postgres wire protocol, and app code decodes rows with `sqlx` traits
//! (`FromRow`, tuples, `Row::get`). So replay connects one `PgConnection`
//! to the row server of `reproit_wire_postgres` in the app, and this module
//! answers the catalog queries that `sqlx` sends first for a type OID that
//! it does not know, from the recorded types. Windows has no Unix socket in
//! `sqlx`, so there the server listens on loopback.

use std::path::Path;
use std::time::Duration;

use reproit_wire_postgres::server::{self, Answers, Catalog, Cell, Endpoint};
use reproit_wire_postgres::types::{PgKind, PgTypes};
use reproit_wire_postgres::value::{CHAR, NAME, OID, TEXT};
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow, PgSslMode};
use sqlx::{ConnectOptions, Connection};

/// Connect, the catalog queries, one query, and close.
const EXCHANGE_TIME: Duration = Duration::from_secs(10);
/// The server answers each other query with the recorded rows.
const SQL: &str = "SELECT 'reproit replay'";

/// The catalog queries that `sqlx` sends to learn a type.
#[derive(Clone, Copy, Debug)]
enum Statement {
    Type,
    Labels,
    Attributes,
    Subtype,
}

struct Sqlx;

impl Catalog for Sqlx {
    type Query = Statement;

    fn query(&self, sql: &str) -> Option<Statement> {
        let catalog = [
            ("pg_catalog.pg_type", Statement::Type),
            ("pg_catalog.pg_enum", Statement::Labels),
            ("pg_catalog.pg_attribute", Statement::Attributes),
            ("pg_catalog.pg_range", Statement::Subtype),
        ];
        let found = catalog.into_iter().find(|(table, _)| sql.contains(table));
        found.map(|(_, statement)| statement)
    }

    fn columns(&self, statement: Statement) -> &'static [(&'static str, u32)] {
        match statement {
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

    fn rows(&self, statement: Statement, types: &PgTypes, oid: u32) -> Vec<Vec<Cell>> {
        let Some(ty) = types.get(oid) else {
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
    let answers = Answers::new(result, &Sqlx)?;
    let failed = |error: &dyn std::fmt::Display| format!("replay rows: {error}");
    let (listener, endpoint) = server::listen(dir).map_err(|e| failed(&e))?;
    let server = async {
        let socket = listener.accept().await.map_err(|e| failed(&e))?;
        server::serve(socket, &answers)
            .await
            .map_err(|e| failed(&e))
    };
    let client = async {
        let options = connect_options(&endpoint)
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

#[cfg(unix)]
fn connect_options(endpoint: &Endpoint) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass()
        .socket(&endpoint.dir)
        .port(endpoint.port)
}

#[cfg(not(unix))]
fn connect_options(endpoint: &Endpoint) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(endpoint.port)
}

#[cfg(test)]
mod tests;
