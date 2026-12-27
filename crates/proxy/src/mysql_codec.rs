//! MySQL framing: packets, greeting flags, commands, tags, parameters, and reply ends.

use std::collections::HashMap;

use reproit_record::{Body, Call, OpId};

use crate::sql_scan::runs_text;
use crate::{Parsed, ProxyError, check_size, strip_sql_tag};

pub const CLIENT_PROTOCOL_41: u32 = 0x200;
pub const CLIENT_SSL: u32 = 0x800;
pub const CLIENT_DEPRECATE_EOF: u32 = 1 << 24;
/// Cleared for the app: TLS, compression, zstd, optional metadata, and query attributes.
pub const CLEARED_CAPS: u32 = CLIENT_SSL | 0x20 | (1 << 25) | (1 << 26) | (1 << 27);
/// Cleared flags that change the stream, so a response with one is relayed raw.
pub const UNMASKABLE_CAPS: u32 = CLIENT_SSL | 0x20;
pub const MAX_STATEMENTS: usize = 10_000;
/// The ID that names the last prepared statement. `MariaDB` Connector/C sends an execute with it
/// right after the prepare, before the reply gives the real ID.
pub const LAST_PREPARED: u32 = u32::MAX;
const MORE_RESULTS: u16 = 0x0008;

pub type Params = Vec<Option<Body>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub seq: u8,
    pub payload: Vec<u8>,
}

/// # Errors
/// The packet is over the frame limit, which also refuses packets split at 16 MiB.
pub fn mysql_packet(buf: &[u8]) -> Parsed<Packet> {
    let [a, b, c, seq, ..] = *buf else { return Ok(None) };
    let len = usize::from(a) | usize::from(b) << 8 | usize::from(c) << 16;
    check_size(len)?;
    Ok(buf.get(4..4 + len).map(|payload| (Packet { seq, payload: payload.to_vec() }, 4 + len)))
}

/// Payloads are under the frame limit, so the length fits in 3 bytes.
#[must_use]
pub fn encode_packet(seq: u8, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX).to_le_bytes();
    [&[len[0], len[1], len[2], seq], payload].concat()
}

/// Clears `CLEARED_CAPS` in a protocol 10 greeting. Returns it and the server flags.
/// # Errors
/// The payload is not a protocol 10 greeting with both halves of the flags.
pub fn rewrite_greeting(payload: &[u8]) -> Result<(Vec<u8>, u32), ProxyError> {
    let end = payload.iter().position(|&b| b == 0).filter(|_| payload.first() == Some(&10));
    // After the version: connection ID, scramble part 1, filler, flags, charset, status, flags.
    let at = end.ok_or(ProxyError::Unsupported("mysql greeting"))? + 1 + 4 + 8 + 1;
    let Some(&[l0, l1, _, _, _, u0, u1]) = payload.get(at..at + 7) else {
        return Err(ProxyError::Malformed("mysql greeting"));
    };
    let caps = u32::from_le_bytes([l0, l1, u0, u1]);
    let kept = (caps & !CLEARED_CAPS).to_le_bytes();
    let mut out = payload.to_vec();
    out[at..at + 2].copy_from_slice(&kept[..2]);
    out[at + 5..at + 7].copy_from_slice(&kept[2..]);
    Ok((out, caps))
}

/// The greeting when none was recorded. The scramble is fixed: replay accepts any password.
pub fn replay_greeting() -> Vec<u8> {
    let caps = (0xDFFF_FFFFu32 & !CLEARED_CAPS).to_le_bytes();
    let head = [caps[0], caps[1], 255, 2, 0, caps[2], caps[3], 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let tail = b"reproit-salt\0caching_sha2_password\0";
    encode_packet(0, &[b"\x0a8.4.0-reproit\0\x01\0\0\0reproit1\0", &head[..], tail].concat())
}

/// Clears `CLEARED_CAPS` in the client flags, so that the server agrees to what the app saw.
#[must_use]
pub fn mask_response(mut response: Packet) -> Packet {
    let caps = (client_caps(&response.payload) & !CLEARED_CAPS).to_le_bytes();
    response.payload[..4].copy_from_slice(&caps);
    response
}

pub fn client_caps(payload: &[u8]) -> u32 {
    payload.get(..4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Query,
    Prepare,
    Execute(u32),
    /// `COM_STMT_CLOSE`, which has no reply.
    Close(u32),
    /// `COM_PING`, `COM_INIT_DB`, `COM_STMT_RESET`: one OK or ERR that is not recorded.
    Plain,
    /// `COM_RESET_CONNECTION`: as `Plain`, and it closes all prepared statements.
    Reset,
    Quit,
}

/// # Errors
/// The command is one that the proxy does not follow, so that record mode fails open.
pub fn mysql_command(payload: &[u8]) -> Result<Command, ProxyError> {
    // A short ID reads as 0, which no statement has.
    let id = || client_caps(payload.get(1..).unwrap_or_default());
    Ok(match payload.first() {
        Some(0x01) => Command::Quit,
        Some(0x03) => Command::Query,
        Some(0x16) => Command::Prepare,
        Some(0x17) => Command::Execute(id()),
        Some(0x19) => Command::Close(id()),
        Some(0x02 | 0x0E | 0x1A) => Command::Plain,
        Some(0x1F) => Command::Reset,
        _ => return Err(ProxyError::Unsupported("mysql command")),
    })
}

type CommandCall = (Option<Call>, Option<OpId>, Option<Vec<u8>>);

/// The call of a command (none for a fixed reply or no reply), its tag, and its payload
/// without the tag. Keeps `stmts` up to date, except for a prepare: its reply has the ID.
pub(crate) fn command_call(
    command: Command,
    payload: &[u8],
    stmts: &mut HashMap<u32, Statement>,
) -> Result<CommandCall, ProxyError> {
    let mysql = |sql, params, execute| Some(Call::Mysql { sql, params, execute });
    Ok(match command {
        Command::Query | Command::Prepare => {
            let (tag, sql, stripped) = strip_tag(payload);
            if command == Command::Prepare {
                let param_count = placeholder_count(&sql);
                let stmt = Statement {
                    sql: sql.clone(),
                    tag: tag.clone(),
                    param_count,
                    ..Statement::default()
                };
                stmts.insert(LAST_PREPARED, stmt);
            }
            (mysql(sql, vec![], command == Command::Query), tag, stripped)
        }
        Command::Execute(id) => {
            let stmt = stmts.get_mut(&id).ok_or(ProxyError::Unsupported("mysql statement"))?;
            let params = execute_params(payload, stmt)?;
            let Statement { sql, tag, types, .. } = stmt.clone();
            if id == LAST_PREPARED {
                // The next execute names the real ID and leaves out the types.
                let same = stmts.values_mut().filter(|s| s.sql == sql && s.types.is_empty());
                same.for_each(|s| s.types.clone_from(&types));
            }
            (mysql(sql, params, true), tag, None)
        }
        Command::Reset => {
            stmts.clear();
            (None, None, None)
        }
        Command::Close(id) => (stmts.remove(&id).and(None), None, None),
        Command::Plain | Command::Quit => (None, None, None),
    })
}

/// The op ID, SQL, and new payload of a query or prepare that had a tag. Not UTF-8: no tag.
#[must_use]
pub fn strip_tag(payload: &[u8]) -> (Option<OpId>, String, Option<Vec<u8>>) {
    let sql = payload.get(1..).unwrap_or_default();
    let Ok(text) = std::str::from_utf8(sql) else {
        return (None, String::from_utf8_lossy(sql).into_owned(), None);
    };
    let (tag, stripped) = strip_sql_tag(text);
    let changed = tag.as_ref().map(|_| [&payload[..1], stripped.as_bytes()].concat());
    (tag, stripped, changed)
}

/// A prepared statement. An execute sends parameter `types` only when they change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub tag: Option<OpId>,
    pub param_count: u16,
    pub types: Vec<[u8; 2]>,
    /// The number of the command of the connection that used it last.
    pub used: u64,
}

/// The `?` placeholders of `sql` outside strings, quoted names, and comments.
#[must_use]
pub fn placeholder_count(sql: &str) -> u16 {
    let (mut count, mut rest) = (0u16, sql);
    while let Some(at) = rest.find(['?', '\'', '"', '`', '#', '-', '/']) {
        let tail = &rest[at..];
        let quote = tail.as_bytes()[0];
        let skip = match quote {
            b'?' => {
                count = count.saturating_add(1);
                1
            }
            // A doubled quote ends one string and starts the next, which gives the same count.
            b'\'' | b'"' | b'`' => quoted_len(tail.as_bytes(), quote),
            b'#' => tail.find('\n').unwrap_or(tail.len()),
            // `5--?` subtracts a negative number: a comment needs a space after the dashes.
            b'-' if tail[1..].starts_with('-') && !tail[2..].starts_with(|c: char| c > ' ') => {
                tail.find('\n').unwrap_or(tail.len())
            }
            b'/' if tail[1..].starts_with('*') && !runs_text(&tail[2..]) => {
                // The `*` that opens the comment does not close it: `/*/` has no end.
                tail[2..].find("*/").map_or(tail.len(), |end| end + 4)
            }
            _ => 1,
        };
        rest = &tail[skip..];
    }
    count
}

/// The length of the quoted text at the start of `text`, with both quotes.
fn quoted_len(text: &[u8], quote: u8) -> usize {
    let mut at = 1;
    while at < text.len() && text[at] != quote {
        at += if text[at] == b'\\' && quote != b'`' { 2 } else { 1 };
    }
    // An escape can step over the end, or into a multi-byte character only at its first byte.
    (at + 1).min(text.len())
}

/// The parameter values of a `COM_STMT_EXECUTE` payload, as binary protocol bytes.
/// # Errors
/// A cursor is asked for, the types are unknown, or the payload is too short.
pub fn execute_params(payload: &[u8], stmt: &mut Statement) -> Result<Params, ProxyError> {
    let mut cur = Cur(payload.get(5..).unwrap_or_default());
    if cur.byte()? != 0 {
        return Err(ProxyError::Unsupported("mysql execute flags"));
    }
    cur.take(4)?; // The iteration count, always 1.
    let count = usize::from(stmt.param_count);
    let nulls = cur.take(count.div_ceil(8))?;
    if count > 0 && cur.byte()? == 1 {
        stmt.types = cur.take(count * 2)?.chunks(2).map(|t| [t[0], t[1]]).collect();
    }
    if stmt.types.len() != count {
        return Err(ProxyError::Malformed("mysql execute without parameter types"));
    }
    let null = |i: usize| nulls[i / 8] & (1 << (i % 8)) != 0;
    let mut values = stmt.types.iter().enumerate();
    values.try_fold(Vec::new(), |mut out, (i, &[kind, _])| {
        out.push(if null(i) { None } else { Some(cur.value(kind)?) });
        Ok(out)
    })
}

/// The statement ID, column count, and parameter count of a prepare OK.
pub fn prepare_ok(payload: &[u8]) -> Result<(u32, u16, u16), ProxyError> {
    let mut cur = Cur(payload);
    if cur.byte()? != 0 {
        return Err(ProxyError::Malformed("mysql prepare reply"));
    }
    Ok((u32::try_from(cur.uint(4)?).unwrap_or(0), cur.u16()?, cur.u16()?))
}

/// Finds the last packet of one reply (a prepare reply, or OK, ERR, or result sets).
pub struct ReplyCut {
    prepare: bool,
    /// Both sides set `CLIENT_DEPRECATE_EOF`: no EOF after definitions, and OK ends rows.
    deprecate_eof: bool,
    state: State,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Start,
    /// Definition and EOF packets to skip, then rows (true) or the end (false).
    Skip(u64, bool),
    Rows,
}

impl ReplyCut {
    #[must_use]
    pub fn new(prepare: bool, deprecate_eof: bool) -> Self {
        Self { prepare, deprecate_eof, state: State::Start }
    }

    /// True when `payload` is the last packet of the reply.
    /// # Errors
    /// The packet does not fit the reply, or it asks for a `LOAD DATA LOCAL` file.
    pub fn feed(&mut self, payload: &[u8]) -> Result<bool, ProxyError> {
        let eof = u64::from(!self.deprecate_eof);
        let mut rest = Cur(payload.get(1..).unwrap_or_default());
        Ok(match (self.state, self.prepare, payload.first()) {
            (_, _, None) => return Err(ProxyError::Malformed("empty mysql packet")),
            (State::Skip(left, rows), ..) => !self.go(left - 1, rows),
            (State::Start | State::Rows, _, Some(0xFF)) => true,
            (State::Start, true, _) => {
                let (_, columns, params) = prepare_ok(payload)?;
                let defs = |n: u16| if n == 0 { 0 } else { u64::from(n) + eof };
                !self.go(defs(columns) + defs(params), false)
            }
            (State::Start, _, Some(0x00)) => self.more(rest.ok_status()?),
            // A column count. LOAD DATA LOCAL (0xFB) fails here, and a huge count only grows.
            (State::Start, ..) => !self.go(Cur(payload).lenenc()?.saturating_add(eof), true),
            // A row that starts with 0xFE would be 16 MiB or more, which the framing refuses.
            (State::Rows, _, Some(0xFE)) if self.deprecate_eof => self.more(rest.ok_status()?),
            (State::Rows, _, Some(0xFE)) => self.more(rest.take(2).and_then(|_| rest.u16())?),
            (State::Rows, ..) => false,
        })
    }

    /// False when the reply has ended.
    fn go(&mut self, skip: u64, rows: bool) -> bool {
        self.state = match (skip, rows) {
            (0, true) => State::Rows,
            (0, false) => return false,
            _ => State::Skip(skip, rows),
        };
        true
    }

    fn more(&mut self, status: u16) -> bool {
        self.state = State::Start;
        status & MORE_RESULTS == 0
    }
}

/// Code 1105 (unknown error), SQLSTATE HY000.
pub fn err_packet(seq: u8, message: &str) -> Vec<u8> {
    encode_packet(seq, &[b"\xff\x51\x04#HY000", message.as_bytes()].concat())
}

pub fn ok_packet(seq: u8) -> Vec<u8> {
    encode_packet(seq, &[0, 0, 0, 2, 0, 0, 0])
}

struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], ProxyError> {
        let head = self.0.get(..len).ok_or(ProxyError::Malformed("mysql packet body"))?;
        self.0 = &self.0[len..];
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, ProxyError> {
        Ok(self.take(1)?[0])
    }

    fn uint(&mut self, size: usize) -> Result<u64, ProxyError> {
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(self.take(size)?);
        Ok(u64::from_le_bytes(bytes))
    }

    fn u16(&mut self) -> Result<u16, ProxyError> {
        self.uint(2).map(|n| u16::try_from(n).unwrap_or(0))
    }

    fn lenenc(&mut self) -> Result<u64, ProxyError> {
        match self.byte()? {
            first @ 0..=0xFA => Ok(u64::from(first)),
            0xFC => self.uint(2),
            0xFD => self.uint(3),
            0xFE => self.uint(8),
            _ => Err(ProxyError::Malformed("mysql length")),
        }
    }

    /// The status flags of an OK body, after the rows changed and the insert ID.
    fn ok_status(&mut self) -> Result<u16, ProxyError> {
        self.lenenc()?;
        self.lenenc()?;
        self.u16()
    }

    /// The bytes of one binary protocol value, without its length prefix.
    fn value(&mut self, kind: u8) -> Result<Body, ProxyError> {
        let width = match kind {
            0x01 => 1,                                       // TINY
            0x02 | 0x0D => 2,                                // SHORT, YEAR
            0x03 | 0x04 | 0x09 => 4,                         // LONG, FLOAT, INT24
            0x05 | 0x08 => 8,                                // DOUBLE, LONGLONG
            0x06 => 0,                                       // NULL
            0x07 | 0x0A..=0x0C => usize::from(self.byte()?), // dates and times
            _ => usize::try_from(self.lenenc()?).map_err(|_| ProxyError::Malformed("length"))?,
        };
        Ok(Body::from_bytes(self.take(width)?))
    }
}
