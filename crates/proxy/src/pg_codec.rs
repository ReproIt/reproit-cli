//! Postgres protocol v3 framing: the startup packet, typed messages, the client messages that
//! make up a round trip, the SQL tag, and the backend messages that replay writes.

use reproit_capsule::wire::bytes::Bytes;
use reproit_record::{OpId, PgType};

use crate::reader::Reader;
use crate::sql_scan::comments;
use crate::{ProxyError, check_size};

/// What names the op that has a connection, in a comment or in a [`FrontendMsg::Hold`].
const HOLD: &str = "reproit:hold=";
const SSL_REQUEST: u32 = 80_877_103;
const GSSENC_REQUEST: u32 = 80_877_104;
const CANCEL_REQUEST: u32 = 80_877_102;
/// A startup packet is small. A bigger length means the bytes are not Postgres.
const MAX_STARTUP_BYTES: usize = 10_000;

/// The first packet on a connection. `Cancel` and `Message` keep their raw bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Startup {
    Ssl,
    GssEnc,
    Cancel(Vec<u8>),
    Message(Vec<u8>),
}

/// Parses the untyped startup packet at the start of `buf`.
///
/// # Errors
/// The length or the request code is not valid.
pub fn startup_frame(buf: &[u8]) -> Result<Option<(Startup, usize)>, ProxyError> {
    if buf.len() < 8 {
        return Ok(None);
    }
    let len = be_u32(&buf[..4]) as usize;
    if !(8..=MAX_STARTUP_BYTES).contains(&len) {
        return Err(ProxyError::Malformed("startup length"));
    }
    if buf.len() < len {
        return Ok(None);
    }
    let raw = buf[..len].to_vec();
    let packet = match be_u32(&buf[4..8]) {
        SSL_REQUEST => Startup::Ssl,
        GSSENC_REQUEST => Startup::GssEnc,
        CANCEL_REQUEST => Startup::Cancel(raw),
        code if code >> 16 == 3 => Startup::Message(raw),
        _ => return Err(ProxyError::Unsupported("postgres protocol version")),
    };
    Ok(Some((packet, len)))
}

/// One typed message: a tag byte, then a length that counts itself and the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgFrame {
    pub tag: u8,
    pub body: Vec<u8>,
}

/// Parses one typed message at the start of `buf`.
///
/// # Errors
/// The length is below 4 or over the frame limit.
pub fn pg_frame(buf: &[u8]) -> Result<Option<(PgFrame, usize)>, ProxyError> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let len = be_u32(&buf[1..5]) as usize;
    if len < 4 {
        return Err(ProxyError::Malformed("message length"));
    }
    check_size(len)?;
    if buf.len() < len + 1 {
        return Ok(None);
    }
    let frame = PgFrame { tag: buf[0], body: buf[5..=len].to_vec() };
    Ok(Some((frame, len + 1)))
}

/// Encodes one typed message.
#[must_use]
pub fn encode_msg(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(tag);
    out.extend_from_slice(&len_u32(body.len() + 4).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// A client message in the query phase. Parse keeps the bytes after its SQL (the parameter
/// types) so that it can be encoded again after the tag is removed. `binary` of Bind holds the
/// result formats: none (all text), one for all columns, or one per column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontendMsg {
    Query {
        sql: String,
    },
    Parse {
        name: String,
        sql: String,
        rest: Vec<u8>,
    },
    Bind {
        portal: String,
        statement: String,
        params: Vec<Option<Vec<u8>>>,
        binary: Vec<bool>,
    },
    Describe {
        kind: u8,
        name: String,
    },
    Execute {
        portal: String,
    },
    Close {
        kind: u8,
        name: String,
    },
    Sync,
    Flush,
    Terminate,
    /// A `CopyData` that holds `reproit:hold=<op>`. The proxy keeps it and nothing answers it, so a
    /// driver can send it with its next statement. A server ignores `CopyData` outside of a COPY,
    /// so it also does no harm on a connection that the proxy only relays.
    Hold(Option<OpId>),
}

impl FrontendMsg {
    /// The server answers this message before Sync, with one completion message (`1`, `2`,
    /// `T` or `n`, `C` or `s` or `I`, `3`) or an error. A Flush sends those answers at once.
    pub(crate) fn answered_before_sync(&self) -> bool {
        matches!(
            self,
            Self::Parse { .. }
                | Self::Bind { .. }
                | Self::Describe { .. }
                | Self::Execute { .. }
                | Self::Close { .. }
        )
    }

    /// The SQL of a Query or Parse, which may hold a tag.
    pub fn sql_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Query { sql } | Self::Parse { sql, .. } => Some(sql),
            _ => None,
        }
    }

    /// Encodes a Query or Parse again, for example after its tag was removed.
    #[must_use]
    pub fn encode_sql_msg(&self) -> Option<Vec<u8>> {
        match self {
            Self::Query { sql } => Some(encode_msg(b'Q', &cstr_bytes(sql))),
            Self::Parse { name, sql, rest } => {
                let mut body = cstr_bytes(name);
                body.extend(cstr_bytes(sql));
                body.extend_from_slice(rest);
                Some(encode_msg(b'P', &body))
            }
            _ => None,
        }
    }
}

/// Parses a client message of the query phase.
///
/// # Errors
/// The body is malformed, or the message is one that the proxy does not follow (COPY data,
/// function calls), so that record mode fails open.
pub fn parse_frontend(frame: &PgFrame) -> Result<FrontendMsg, ProxyError> {
    let mut cur = Reader::new(&frame.body, "message body");
    let msg = match frame.tag {
        b'Q' => FrontendMsg::Query { sql: text(&mut cur)? },
        b'P' => {
            let (name, sql, rest) = (text(&mut cur)?, text(&mut cur)?, cur.rest().to_vec());
            let types = usize::from(cur.be_u16()?);
            cur.take(types * 4)?;
            FrontendMsg::Parse { name, sql, rest }
        }
        b'B' => parse_bind(&mut cur)?,
        b'D' => FrontendMsg::Describe { kind: cur.u8()?, name: text(&mut cur)? },
        b'E' => {
            let portal = text(&mut cur)?;
            cur.be_i32()?; // The row limit.
            FrontendMsg::Execute { portal }
        }
        b'C' => FrontendMsg::Close { kind: cur.u8()?, name: text(&mut cur)? },
        b'S' => FrontendMsg::Sync,
        b'H' => FrontendMsg::Flush,
        b'X' => FrontendMsg::Terminate,
        b'd' => {
            let text = std::str::from_utf8(cur.rest()).ok().and_then(|t| t.strip_prefix(HOLD));
            return hold_op(text.unwrap_or("?")).map(FrontendMsg::Hold);
        }
        _ => return Err(ProxyError::Unsupported("postgres client message")),
    };
    // The server refuses the message then. Without its tag the proxy would send a valid one, and
    // the server would run SQL that it must refuse.
    if cur.rest().is_empty() {
        Ok(msg)
    } else {
        Err(ProxyError::Malformed("bytes after the message"))
    }
}

fn parse_bind(cur: &mut Reader) -> Result<FrontendMsg, ProxyError> {
    let portal = text(cur)?;
    let statement = text(cur)?;
    let formats = usize::from(cur.be_u16()?);
    cur.take(formats * 2)?;
    let count = usize::from(cur.be_u16()?);
    let mut params = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let len = cur.be_i32()?;
        params.push(match usize::try_from(len) {
            Ok(len) => Some(cur.take(len)?.to_vec()),
            Err(_) if len == -1 => None,
            Err(_) => return Err(ProxyError::Malformed("bind parameter length")),
        });
    }
    let binary = (0..usize::from(cur.be_u16()?))
        .map(|_| match usize::from(cur.be_u16()?) {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ProxyError::Malformed("bind result format")),
        })
        .collect::<Result<_, _>>()?;
    Ok(FrontendMsg::Bind { portal, statement, params, binary })
}

/// Removes the first `/*reproit:<op>*/` comment and one space after it, and returns the op ID.
/// A comment with an op ID that is not valid stays in the SQL and gives no tag. So does the same
/// text in a literal, which is data of the app.
#[must_use]
pub fn strip_sql_tag(sql: &str) -> (Option<OpId>, String) {
    let parse = |text: &str| OpId::try_from(text.strip_prefix("reproit:")?.to_owned()).ok();
    strip_comment(sql, false, parse)
}

/// Sets `hold` from a query that is only the comment `/*reproit:hold=<op>*/`, and returns true for
/// one. No op ends the hold. A pool sends it when it lends a connection, so that the statements
/// that an ORM writes itself belong to the op that has the connection.
pub(crate) fn take_hold(sql: &str, hold: &mut Option<OpId>) -> bool {
    let inner = sql.trim().strip_prefix("/*").and_then(|s| s.strip_suffix("*/"));
    let Some(text) = inner.and_then(|s| s.strip_prefix(HOLD)) else { return false };
    let Ok(op) = hold_op(text) else { return false };
    *hold = op;
    true
}

/// The op of a hold, where no text ends the hold. A text that is no op ID is an error.
fn hold_op(text: &str) -> Result<Option<OpId>, ProxyError> {
    let op = (!text.is_empty()).then(|| OpId::try_from(text.to_owned())).transpose();
    op.map_err(|_| ProxyError::Unsupported("postgres client message"))
}

/// Removes the first comment of `sql` that `parse` accepts, and one space after it.
pub(crate) fn strip_comment(
    sql: &str,
    brackets: bool,
    parse: impl Fn(&str) -> Option<OpId>,
) -> (Option<OpId>, String) {
    let found = |(at, text): (usize, &str)| Some((at, at + text.len() + 4, parse(text)?));
    // Most SQL has no tag, so most calls need no scan.
    let hit = sql.contains("reproit:").then(|| comments(sql, brackets).find_map(found));
    let Some((start, end, op)) = hit.flatten() else { return (None, sql.to_owned()) };
    let rest = &sql[end..];
    (Some(op), format!("{}{}", &sql[..start], rest.strip_prefix(' ').unwrap_or(rest)))
}

/// Backend messages that replay writes.
pub struct Backend;

impl Backend {
    #[must_use]
    pub fn auth_ok() -> Vec<u8> {
        encode_msg(b'R', &0u32.to_be_bytes())
    }

    #[must_use]
    pub fn parameter_status(name: &str, value: &str) -> Vec<u8> {
        let mut body = cstr_bytes(name);
        body.extend(cstr_bytes(value));
        encode_msg(b'S', &body)
    }

    #[must_use]
    pub fn backend_key(pid: u32, secret: u32) -> Vec<u8> {
        let mut body = pid.to_be_bytes().to_vec();
        body.extend_from_slice(&secret.to_be_bytes());
        encode_msg(b'K', &body)
    }

    #[must_use]
    pub fn ready(status: u8) -> Vec<u8> {
        encode_msg(b'Z', &[status])
    }

    /// `RowDescription` with a type per column (`text` when there is none) and the result
    /// formats of a Bind (see [`is_binary`]).
    #[must_use]
    pub fn typed_row_description(columns: &[String], types: &[PgType], binary: &[bool]) -> Vec<u8> {
        let mut body = len_u16(columns.len()).to_be_bytes().to_vec();
        for (i, column) in columns.iter().enumerate() {
            let (oid, size) = type_oid(types.get(i).copied().unwrap_or(PgType::Text));
            body.extend(cstr_bytes(column));
            body.extend_from_slice(&0u32.to_be_bytes()); // table OID
            body.extend_from_slice(&0u16.to_be_bytes()); // column number
            body.extend_from_slice(&oid.to_be_bytes());
            body.extend_from_slice(&size.to_be_bytes());
            body.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
            body.extend_from_slice(&u16::from(is_binary(binary, i)).to_be_bytes());
        }
        encode_msg(b'T', &body)
    }

    /// `ParameterDescription` with one parameter of each type OID.
    #[must_use]
    pub fn parameter_description(oids: &[u32]) -> Vec<u8> {
        let mut body = len_u16(oids.len()).to_be_bytes().to_vec();
        body.extend(oids.iter().flat_map(|oid| oid.to_be_bytes()));
        encode_msg(b't', &body)
    }

    #[must_use]
    pub fn data_row<T: AsRef<[u8]>>(cells: &[Option<T>]) -> Vec<u8> {
        let mut body = len_u16(cells.len()).to_be_bytes().to_vec();
        for cell in cells {
            match cell {
                Some(value) => {
                    let value = value.as_ref();
                    body.extend_from_slice(&len_u32(value.len()).to_be_bytes());
                    body.extend_from_slice(value);
                }
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        encode_msg(b'D', &body)
    }

    #[must_use]
    pub fn command_complete(command: &str) -> Vec<u8> {
        encode_msg(b'C', &cstr_bytes(command))
    }
}

/// `ErrorResponse` with severity ERROR, a SQLSTATE code, and a message.
#[must_use]
pub fn error_response(code: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', "ERROR"), (b'V', "ERROR"), (b'C', code), (b'M', message)] {
        body.push(field);
        body.extend(cstr_bytes(value));
    }
    body.push(0);
    encode_msg(b'E', &body)
}

/// The transaction status of the last `ReadyForQuery` in `wire`, if `wire` ends with one.
#[must_use]
pub fn last_ready_status(wire: &[u8]) -> Option<u8> {
    match wire {
        [.., b'Z', 0, 0, 0, 5, status] => Some(*status),
        _ => None,
    }
}

/// True when the result formats of a Bind ask for `column` in binary.
#[must_use]
pub fn is_binary(formats: &[bool], column: usize) -> bool {
    match formats {
        [all] => *all,
        each => each.get(column).copied().unwrap_or(false),
    }
}

/// The type OID and the type size (-1 is variable) of a column type.
fn type_oid(ty: PgType) -> (u32, i16) {
    match ty {
        PgType::Int4 => (23, 4),
        PgType::Int8 => (20, 8),
        PgType::Float8 => (701, 8),
        PgType::Bool => (16, 1),
        PgType::Text => (25, -1),
        PgType::Jsonb => (3802, -1),
        PgType::Numeric => (1700, -1),
        PgType::Timestamptz => (1184, 8),
        PgType::Timestamp => (1114, 8),
    }
}

fn cstr_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 1);
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    out
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

// Lengths come from messages that already passed the frame limit, so they fit.
fn len_u32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn len_u16(len: usize) -> u16 {
    u16::try_from(len).unwrap_or(u16::MAX)
}

fn text(cur: &mut Reader) -> Result<String, ProxyError> {
    let text = std::str::from_utf8(cur.read(Bytes::until_nul)?);
    text.map(str::to_owned).map_err(|_| ProxyError::Malformed("string is not UTF-8"))
}
