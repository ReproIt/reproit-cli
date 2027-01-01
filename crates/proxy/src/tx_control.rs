//! Two spellings of one transaction command. A server documents them as the same, and neither
//! returns a row, so replay can give the recorded reply of one to the other.
//!
//! This is a list of whole statements, not a parser. A name, a comment, a second statement, or any
//! other word gives no match, and replay then diverges.

use reproit_record::{Body, Call, MssqlKind, Protocol, Reply, collapse_sql};

use crate::pg_codec::{encode_msg, pg_frame};
use crate::pg_tx::TxStatement;
use crate::sql_scan::{Token, scan};

const READ_COMMITTED: u8 = 1;
const READ_WRITE: u8 = 2;
const NOT_DEFERRABLE: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Begin,
    Commit,
    Rollback,
}

/// A command that opens or ends a transaction with the default modes of the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxControl {
    protocol: Protocol,
    verb: Verb,
    /// The default modes that the statement names.
    modes: u8,
    /// The Postgres steps, or 1. A reply has one answer for each message.
    steps: usize,
    execute: bool,
    /// The statement with single spaces. It holds only keywords, so it is never a secret.
    sql: String,
}

impl TxControl {
    /// `None` for each call that is not exactly one command of the list.
    #[must_use]
    pub fn of(call: &Call) -> Option<Self> {
        let (sql, steps, execute) = match call {
            Call::Postgres { steps } => {
                TxStatement::of(call)?;
                (&steps.last()?.sql, steps.len(), true)
            }
            Call::Mysql { sql, params, execute } if params.is_empty() => (sql, 1, *execute),
            // In a Transaction Manager request, `tran` is the name of a transaction.
            Call::Mssql { kind: MssqlKind::Batch, sql, params, .. } if params.is_empty() => {
                (sql, 1, true)
            }
            _ => return None,
        };
        let protocol = call.protocol();
        let (verb, modes) = command(protocol, sql)?;
        Some(Self { protocol, verb, modes, steps, execute, sql: collapse_sql(sql) })
    }

    #[must_use]
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// True when one of the two names a mode that the other leaves to the server.
    #[must_use]
    pub fn needs_defaults(&self, other: &Self) -> bool {
        self.modes != other.modes
    }

    /// True for a command that a new Postgres connection can send more often than the recorded one.
    #[must_use]
    pub fn repeats(&self) -> bool {
        self.protocol == Protocol::Postgres && self.verb != Verb::Commit
    }

    /// The `reply` to this recorded command as the reply to `live`, when both are the same one.
    #[must_use]
    pub fn reply_to(&self, live: &Self, reply: &Reply) -> Option<Reply> {
        let shape = |c: &Self| (c.protocol, c.verb, c.steps, c.execute);
        if shape(self) != shape(live) {
            return None;
        }
        let Reply::Postgres { wire } = reply else { return Some(reply.clone()) };
        let (bytes, mut at, mut out) = (wire.to_bytes().ok()?, 0, Vec::new());
        while at < bytes.len() {
            let (frame, used) = pg_frame(&bytes[at..]).ok()??;
            match frame.tag {
                // In an open transaction, BEGIN only warns, but a mode can still fail.
                b'N' if self.needs_defaults(live) => return None,
                b'C' if self.verb == Verb::Begin => out.extend(encode_msg(b'C', live.begin_tag())),
                _ => out.extend_from_slice(&bytes[at..at + used]),
            }
            at += used;
        }
        Some(Reply::Postgres { wire: Body::from_bytes(&out) })
    }

    /// Postgres names the command in its reply as the client spelled it.
    fn begin_tag(&self) -> &'static [u8] {
        let start = self.sql.get(..5).is_some_and(|word| word.eq_ignore_ascii_case("start"));
        if start { b"START TRANSACTION\0" } else { b"BEGIN\0" }
    }
}

fn command(protocol: Protocol, sql: &str) -> Option<(Verb, u8)> {
    use Protocol::{Mssql, Mysql, Postgres};
    let sql = sql.trim_ascii();
    let sql = sql.strip_suffix(';').unwrap_or(sql).to_ascii_uppercase().replace(',', " , ");
    let words: Vec<&str> = sql.split_ascii_whitespace().collect();
    Some(match (protocol, words.as_slice()) {
        (
            Postgres,
            ["BEGIN", "WORK" | "TRANSACTION", modes @ ..]
            | ["START", "TRANSACTION", modes @ ..]
            | ["BEGIN", modes @ ..],
        ) => (Verb::Begin, pg_modes(modes)?),
        (Mysql, ["BEGIN"] | ["BEGIN", "WORK"] | ["START", "TRANSACTION"])
        | (Mssql, ["BEGIN", "TRAN" | "TRANSACTION"]) => (Verb::Begin, 0),
        (Mysql, ["START", "TRANSACTION", "READ", "WRITE"]) => (Verb::Begin, READ_WRITE),
        (Postgres, ["COMMIT" | "END"] | ["COMMIT" | "END", "WORK" | "TRANSACTION"])
        | (Mysql, ["COMMIT"] | ["COMMIT", "WORK"])
        | (Mssql, ["COMMIT"] | ["COMMIT", "TRAN" | "TRANSACTION"]) => (Verb::Commit, 0),
        (Postgres, ["ROLLBACK"] | ["ROLLBACK", "WORK" | "TRANSACTION"])
        | (Mysql, ["ROLLBACK"] | ["ROLLBACK", "WORK"])
        | (Mssql, ["ROLLBACK"] | ["ROLLBACK", "TRAN" | "TRANSACTION"]) => (Verb::Rollback, 0),
        _ => return None,
    })
}

/// The modes after `BEGIN`, each at most once, with an optional comma between two.
fn pg_modes(mut words: &[&str]) -> Option<u8> {
    let mut modes = 0;
    while !words.is_empty() {
        let (mode, rest) = match words {
            ["ISOLATION", "LEVEL", "READ", "COMMITTED", rest @ ..] => (READ_COMMITTED, rest),
            ["READ", "WRITE", rest @ ..] => (READ_WRITE, rest),
            ["NOT", "DEFERRABLE", rest @ ..] => (NOT_DEFERRABLE, rest),
            _ => return None,
        };
        if modes & mode != 0 {
            return None;
        }
        modes |= mode;
        words = if let [",", next @ ..] = rest
            && !next.is_empty()
        {
            next
        } else {
            rest
        };
    }
    Some(modes)
}

/// True when `call` can change the default transaction modes of its session, so that a `BEGIN`
/// without modes is no longer equal to one that names them.
#[must_use]
pub fn sets_tx_defaults(call: &Call) -> bool {
    match call {
        Call::Postgres { steps } => steps.iter().any(|step| {
            let params = step.params.iter().flatten().filter_map(Body::as_text);
            params.chain([step.sql.as_str()]).any(names_pg_default)
        }),
        Call::Mysql { sql, .. } => {
            let sql = collapse_sql(sql).to_ascii_lowercase();
            let names = sql.contains("read only") || sql.contains("_read_only");
            names && !sql.starts_with("select")
        }
        _ => false,
    }
}

/// True for a Postgres `ROLLBACK AND CHAIN` or `ABORT AND CHAIN`. It opens a new transaction, so it
/// is no `ROLLBACK`.
#[must_use]
pub fn rolls_back_and_chains(call: &Call) -> bool {
    let Call::Postgres { steps } = call else { return false };
    steps.last().is_some_and(|step| {
        // Without its comments. A comment that can hold a value stays, as more words.
        let words: Vec<String> = match scan(&step.sql) {
            Some(tokens) => tokens.iter().filter_map(Token::name).map(str::to_owned).collect(),
            None => step.sql.to_lowercase().split_whitespace().map(str::to_owned).collect(),
        };
        words.first().is_some_and(|word| word == "rollback" || word == "abort")
            && words.windows(2).any(|pair| pair[0] == "and" && pair[1].starts_with("chain"))
    })
}

fn names_pg_default(text: &str) -> bool {
    let text = collapse_sql(text).to_ascii_lowercase();
    let names = text.contains("default_transaction_") || text.contains("session characteristics");
    names && !text.starts_with("show")
}

/// As [`sets_tx_defaults`], for the startup packet of a Postgres client.
pub(crate) fn startup_sets_tx_defaults(packet: &[u8]) -> bool {
    names_pg_default(&String::from_utf8_lossy(packet))
}

/// True when a recorded Postgres session started with read-only transactions. Since Postgres 14
/// the server reports this setting, and it reports no other transaction mode.
#[must_use]
pub fn starts_read_only(reply: &Reply) -> bool {
    const SETTING: &[u8] = b"default_transaction_read_only\0on\0";
    let Reply::Postgres { wire } = reply else { return false };
    wire.to_bytes().is_ok_and(|wire| wire.windows(SETTING.len()).any(|at| at == SETTING))
}
