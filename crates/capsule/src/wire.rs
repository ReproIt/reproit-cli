//! Readers and writers of recorded bytes, one for each format. They hold no rule about secrets:
//! redaction, `show`, and `export` decide what a value becomes. See docs/redaction-architecture.md.
//!
//! A reader returns `None` for bytes that it cannot read to their end, so a caller never works on a
//! part of a value. `edit_*` functions change values in place, and each other byte stays.

use serde_json::Value;

pub mod bson;
pub mod bytes;
pub mod compressed;
pub mod http;
pub mod json;
pub mod mssql;
pub mod mysql;
pub mod pg;
pub mod protobuf;
pub mod resp;

/// The bytes of each cell of a row. `None` is NULL.
pub type Cells = Vec<Option<Vec<u8>>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    /// The table column behind an alias, when the protocol names it.
    pub origin: String,
    /// False for numbers and dates, which cannot hold a token.
    pub text: bool,
}

/// One result of a statement: rows, or only what the statement did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResultSet {
    /// `None` when the statement returns no rows.
    pub columns: Option<Vec<Column>>,
    pub rows: Vec<Vec<Value>>,
    /// The Postgres command tag, such as `INSERT 0 1`.
    pub command: Option<String>,
    pub affected_rows: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
}

/// The values of a SQL reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decoded {
    pub results: Vec<ResultSet>,
    pub error: Option<DbError>,
    /// True when the reply did not name its columns, so nothing says which cell is a secret.
    pub unnamed: bool,
}

/// What a writer must know about the type of a SQL cell to put another value in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Number,
    /// A date, with or without a time.
    Date,
    /// A type that holds no private value, such as a boolean or a time of day.
    Plain,
    Uuid,
    /// Bytes, which `text` gives in hex.
    Bytes,
    /// A binary network address.
    Network,
    Text,
}
