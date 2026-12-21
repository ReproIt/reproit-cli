//! SQL Server calls: what the app sent in one TDS request, without the parts that change in
//! every process (the transaction descriptor and the request count of the `ALL_HEADERS` block).

use serde::{Deserialize, Serialize};

use crate::{Body, effect::collapse_sql};

/// What kind of TDS request a call is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MssqlKind {
    /// The login. It holds no field of the request, because the request has the credentials.
    Login,
    /// A `SQLBatch` packet: text with no parameters.
    Batch,
    /// An RPC to `sp_executesql`: `sql` is the statement and `declared` the parameter list.
    Executesql,
    /// Any other RPC: `sql` is the procedure name.
    Rpc,
    /// A transaction manager request: `sql` is `begin`, `commit`, `rollback`, or `save <name>`.
    Transaction,
}

/// One RPC parameter as the driver sent it. `type_info` and `value` are the TDS bytes, so that a
/// `bigint` and an `int` with equal numbers get different keys. `value` is `None` for NULL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MssqlParam {
    pub name: String,
    pub type_info: Body,
    pub value: Option<Body>,
}

impl MssqlKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Batch => "batch",
            Self::Executesql => "executesql",
            Self::Rpc => "rpc",
            Self::Transaction => "transaction",
        }
    }
}

/// The verb in a call key: the first statement that is not a `SET`, since EF Core starts its
/// batches with `SET NOCOUNT ON;`.
pub(crate) fn verb(kind: MssqlKind, sql: &str) -> String {
    match kind {
        MssqlKind::Login => "login".to_owned(),
        MssqlKind::Rpc => "exec".to_owned(),
        MssqlKind::Transaction => first_word(sql).to_owned(),
        MssqlKind::Batch | MssqlKind::Executesql => statements(sql)
            .find(|s| !first_word(s).eq_ignore_ascii_case("set"))
            .or_else(|| statements(sql).next())
            .map_or_else(|| "batch".to_owned(), |s| first_word(s).to_owned()),
    }
}

/// True when a statement of `sql` writes. A `WITH` statement counts when it holds a write verb.
pub(crate) fn writes(kind: MssqlKind, sql: &str) -> bool {
    const VERBS: &[&str] = &["insert", "update", "delete", "merge", "truncate"];
    if matches!(kind, MssqlKind::Login | MssqlKind::Transaction | MssqlKind::Rpc) {
        return false;
    }
    let is_write = |word: &str| VERBS.iter().any(|v| word.eq_ignore_ascii_case(v));
    statements(sql).any(|s| {
        let first = first_word(s);
        if first.eq_ignore_ascii_case("with") {
            return s.split(|c: char| !c.is_ascii_alphanumeric()).any(is_write);
        }
        is_write(first)
    })
}

pub(crate) fn identity(
    kind: MssqlKind,
    sql: &str,
    declared: &str,
    params: &[MssqlParam],
) -> serde_json::Value {
    serde_json::json!(["mssql", kind.name(), collapse_sql(sql), collapse_sql(declared), params])
}

fn statements(sql: &str) -> impl Iterator<Item = &str> {
    sql.split(';').map(str::trim).filter(|s| !s.is_empty())
}

fn first_word(sql: &str) -> &str {
    let sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    sql.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default()
}
