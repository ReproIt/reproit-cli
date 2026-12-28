//! The prepared statements of mssql-jdbc (and `SqlCommand.Prepare`). `sp_prepexec` runs a
//! statement and returns a handle, `sp_execute` runs that handle again, and a batch of
//! `EXEC sp_unprepare` frees handles. A call through a handle is the same call as through
//! `sp_executesql`, so a replay process that prepares at other moments still matches it. The
//! recorded reply holds no handle, and replay adds its own.

use std::collections::HashMap;

use reproit_record::{Call, MssqlKind, OpId};

use crate::ProxyError;
use crate::mssql_request::{Prepared, Request};

/// The most statements that one connection can hold prepared.
const MAX_HANDLES: usize = 4096;
/// The bytes of a `DONE`, `DONEPROC`, or `DONEINPROC` token.
const DONE_BYTES: usize = 13;
const DONE_PROC: u8 = 0xFE;
/// A `RETURNVALUE` of the unnamed `int` output parameter, up to its value.
const HANDLE_VALUE: [u8; 14] = [0xAC, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x26, 4, 4];
const HANDLE_BYTES: usize = HANDLE_VALUE.len() + 4;

/// What a handle stands for.
#[derive(Clone, Debug)]
pub(crate) struct Statement {
    pub(crate) sql: String,
    pub(crate) declared: String,
    pub(crate) tag: Option<OpId>,
}

impl Statement {
    /// The statement of a `sp_prepexec` request.
    pub(crate) fn of(request: &Request) -> Option<Self> {
        let Call::Mssql { sql, declared, .. } = &request.call else { return None };
        let (sql, declared, tag) = (sql.clone(), declared.clone(), request.tag.clone());
        Some(Self { sql, declared, tag })
    }
}

/// The handles of one connection.
#[derive(Debug, Default)]
pub(crate) struct Handles(HashMap<i32, Statement>);

impl Handles {
    pub(crate) fn insert(&mut self, handle: i32, statement: Statement) -> Result<(), ProxyError> {
        if self.0.len() >= MAX_HANDLES {
            return Err(ProxyError::Unsupported("too many mssql prepared statements"));
        }
        self.0.insert(handle, statement);
        Ok(())
    }

    pub(crate) fn remove(&mut self, handle: i32) {
        self.0.remove(&handle);
    }

    /// Gives the `sp_execute` in `request` the SQL, declaration, and tag of its handle.
    pub(crate) fn resolve(&self, request: &mut Request) -> Result<(), ProxyError> {
        let Some(Prepared::Execute { handle }) = request.prepared else { return Ok(()) };
        let statement =
            self.0.get(&handle).ok_or(ProxyError::Unsupported("mssql unknown statement handle"))?;
        if let Call::Mssql { sql, declared, .. } = &mut request.call {
            sql.clone_from(&statement.sql);
            declared.clone_from(&statement.declared);
        }
        request.tag.clone_from(&statement.tag);
        Ok(())
    }
}

/// Removes the handle from the reply to a `sp_prepexec` and returns it.
pub(crate) fn take_handle(reply: &mut Vec<u8>) -> Option<i32> {
    let done = reply.len().checked_sub(DONE_BYTES)?;
    let at = done.checked_sub(HANDLE_BYTES)?;
    if reply[done] != DONE_PROC || !reply[at..].starts_with(&HANDLE_VALUE) {
        return None;
    }
    let value = reply[at + HANDLE_VALUE.len()..done].first_chunk::<4>().copied()?;
    reply.drain(at..done);
    Some(i32::from_le_bytes(value))
}

/// Puts `handle` into the reply to a `sp_prepexec`, before its `DONEPROC`.
pub(crate) fn add_handle(reply: &mut Vec<u8>, handle: i32) {
    let Some(done) = reply.len().checked_sub(DONE_BYTES) else { return };
    if reply[done] == DONE_PROC {
        let value = [&HANDLE_VALUE[..], &handle.to_le_bytes()].concat();
        reply.splice(done..done, value);
    }
}

/// The handles that `request` frees, when it is the batch that mssql-jdbc writes for that:
/// `EXEC sp_unprepare 1;EXEC sp_unprepare 2`, with no tag and no other statement.
pub(crate) fn unprepared(request: &Request) -> Option<Vec<i32>> {
    let Call::Mssql { kind: MssqlKind::Batch, sql, .. } = &request.call else { return None };
    if request.tag.is_some() {
        return None;
    }
    let statements = sql.split(';').filter(|statement| !statement.is_empty());
    let handles: Option<Vec<i32>> = statements
        .map(|statement| statement.strip_prefix("EXEC sp_unprepare ")?.parse().ok())
        .collect();
    handles.filter(|handles| !handles.is_empty())
}
