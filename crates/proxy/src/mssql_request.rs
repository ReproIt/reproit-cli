//! The client requests that the proxy records: `SQLBatch`, RPC to `sp_executesql`, `sp_prepexec`,
//! `sp_execute`, or a named procedure, and transaction manager requests. Each becomes a call without the parts that
//! change in every process (the `ALL_HEADERS` block with the transaction descriptor) and without
//! the op tag.

use reproit_record::{Body, Call, MssqlKind, MssqlParam, OpId};

use crate::ProxyError;
use crate::mssql_codec::{RPC, SQL_BATCH, TRANSACTION_MANAGER};
use crate::pg_codec::strip_comment;

const MAX_PARAMS: usize = 4096;
/// The well-known procedure ID of `sp_executesql`.
const SP_EXECUTESQL: u16 = 10;
const SP_EXECUTE: u16 = 12;
const SP_PREPEXEC: u16 = 13;
const NVARCHAR: u8 = 0xE7;
const NCHAR: u8 = 0xEF;
const PLP_UNKNOWN: u64 = 0xFFFF_FFFF_FFFF_FFFE;
const PLP_NULL: u64 = u64::MAX;

/// A request, as the proxy keeps it.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub call: Call,
    pub tag: Option<OpId>,
    /// The payload of the message without the tag, when the SQL had one.
    pub rewritten: Option<Vec<u8>>,
    /// Set for a call through a prepared statement handle.
    pub prepared: Option<Prepared>,
}

/// How a request uses a prepared statement handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// `sp_prepexec`, which also frees the handle `old` when it is not zero.
    Prepare { old: i32 },
    /// `sp_execute`. The call has no SQL until the handle is looked up.
    Execute { handle: i32 },
}

/// # Errors
/// The request is malformed, or it is one that the proxy does not follow (`sp_prepare` and cursor
/// RPCs, several RPCs in one message, table-valued parameters, other transaction requests).
pub fn parse_request(kind: u8, payload: &[u8]) -> Result<Request, ProxyError> {
    let total = payload
        .get(..4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (4..=payload.len()).contains(n))
        .ok_or(ProxyError::Malformed("mssql ALL_HEADERS"))?;
    match kind {
        SQL_BATCH => batch(payload, total),
        RPC => rpc(payload, total),
        TRANSACTION_MANAGER => transaction(payload, total),
        _ => Err(ProxyError::Unsupported("mssql request type")),
    }
}

fn batch(payload: &[u8], at: usize) -> Result<Request, ProxyError> {
    let sql = utf16(&payload[at..])?;
    let (tag, stripped) = strip_mssql_tag(&sql);
    let rewritten = tag.as_ref().map(|_| [&payload[..at], &utf16_bytes(&stripped)[..]].concat());
    let call = Call::Mssql {
        kind: MssqlKind::Batch,
        sql: stripped,
        declared: String::new(),
        params: vec![],
    };
    Ok(Request { call, tag, rewritten, prepared: None })
}

fn transaction(payload: &[u8], at: usize) -> Result<Request, ProxyError> {
    let mut cur = Cur { buf: payload, pos: at };
    let name = |cur: &mut Cur| -> Result<String, ProxyError> {
        let chars = usize::from(cur.u8()?);
        cur.utf16(chars)
    };
    let sql = match cur.u16()? {
        5 => {
            let level = cur.u8()?;
            let name = name(&mut cur)?;
            let level = if level == 0 { String::new() } else { format!(" isolation {level}") };
            format!("begin{level} {name}")
        }
        verb @ (7 | 8) => {
            let name = name(&mut cur)?;
            // A commit that starts another transaction needs a second name and flags.
            if cur.u8()? & 1 != 0 {
                return Err(ProxyError::Unsupported("mssql chained transaction"));
            }
            format!("{} {name}", if verb == 7 { "commit" } else { "rollback" })
        }
        9 => format!("save {}", name(&mut cur)?),
        _ => return Err(ProxyError::Unsupported("mssql transaction manager request")),
    };
    let sql = sql.trim().to_owned();
    let call =
        Call::Mssql { kind: MssqlKind::Transaction, sql, declared: String::new(), params: vec![] };
    Ok(Request { call, tag: None, rewritten: None, prepared: None })
}

/// One RPC parameter with its place in the message.
struct Raw {
    name: String,
    flags: u8,
    info: Vec<u8>,
    value: Option<Vec<u8>>,
    text: Option<String>,
    plp: bool,
    /// The bytes of the value in the payload, with its length prefix.
    span: (usize, usize),
}

fn rpc(payload: &[u8], at: usize) -> Result<Request, ProxyError> {
    let mut cur = Cur { buf: payload, pos: at };
    let first = cur.u16()?;
    let procedure =
        if first == 0xFFFF { Err(cur.u16()?) } else { Ok(cur.utf16(usize::from(first))?) };
    cur.u16()?; // The option flags: recompile and metadata hints.
    let mut raw = Vec::new();
    while !cur.rest().is_empty() {
        if matches!(cur.rest()[0], 0x80 | 0xFF) {
            return Err(ProxyError::Unsupported("mssql batched RPC"));
        }
        if raw.len() >= MAX_PARAMS {
            return Err(ProxyError::Malformed("mssql RPC has too many parameters"));
        }
        raw.push(cur.param()?);
    }
    match procedure {
        Err(SP_EXECUTESQL) => executesql(payload, raw, 0),
        Err(SP_PREPEXEC) => prepexec(payload, raw),
        Err(SP_EXECUTE) => execute(raw),
        Err(_) => Err(ProxyError::Unsupported("mssql prepared statement RPC")),
        Ok(name) => {
            let params = raw.into_iter().map(param).collect();
            let call =
                Call::Mssql { kind: MssqlKind::Rpc, sql: name, declared: String::new(), params };
            Ok(Request { call, tag: None, rewritten: None, prepared: None })
        }
    }
}

/// The statement is the parameter `at`. `sp_executesql` has the declaration after it.
fn executesql(payload: &[u8], mut raw: Vec<Raw>, at: usize) -> Result<Request, ProxyError> {
    let stmt = raw.get(at).and_then(|p| p.text.clone());
    let stmt = stmt.ok_or(ProxyError::Malformed("mssql RPC without a statement"))?;
    let declared_at = |p: &&Raw| p.text.is_some() && matches!(p.name.as_str(), "" | "@params");
    let declared = raw.get(1).filter(declared_at).and_then(|p| p.text.clone());
    let skip = if declared.is_some() { 2 } else { 1 };
    let (tag, sql) = strip_mssql_tag(&stmt);
    let rewritten = tag.as_ref().map(|_| replaced(payload, &raw[at], &sql));
    let params = raw.drain(skip..).map(param).collect();
    let call = Call::Mssql {
        kind: MssqlKind::Executesql,
        sql,
        declared: declared.unwrap_or_default(),
        params,
    };
    Ok(Request { call, tag, rewritten, prepared: None })
}

/// The `int` of a handle parameter. A NULL handle is zero.
fn handle(raw: Option<&Raw>) -> Result<i32, ProxyError> {
    let raw = raw.ok_or(ProxyError::Malformed("mssql RPC without a handle"))?;
    let Some(value) = &raw.value else { return Ok(0) };
    let bytes = <[u8; 4]>::try_from(value.as_slice());
    bytes.map(i32::from_le_bytes).map_err(|_| ProxyError::Malformed("mssql statement handle"))
}

/// `sp_prepexec @handle OUTPUT, @params, @stmt, values...`. The declaration is before the
/// statement, and NULL without parameters.
fn prepexec(payload: &[u8], mut raw: Vec<Raw>) -> Result<Request, ProxyError> {
    let old = handle(raw.first())?;
    let stmt = raw.get(2).and_then(|p| p.text.clone());
    let stmt = stmt.ok_or(ProxyError::Malformed("mssql sp_prepexec without a statement"))?;
    let declared = raw[1].text.clone().unwrap_or_default();
    let (tag, sql) = strip_mssql_tag(&stmt);
    let rewritten = tag.as_ref().map(|_| replaced(payload, &raw[2], &sql));
    let params = raw.drain(3..).map(param).collect();
    let call = Call::Mssql { kind: MssqlKind::Executesql, sql, declared, params };
    Ok(Request { call, tag, rewritten, prepared: Some(Prepared::Prepare { old }) })
}

/// `sp_execute @handle, values...`.
fn execute(mut raw: Vec<Raw>) -> Result<Request, ProxyError> {
    let handle = handle(raw.first())?;
    let params = raw.drain(1..).map(param).collect();
    let call = Call::Mssql {
        kind: MssqlKind::Executesql,
        sql: String::new(),
        declared: String::new(),
        params,
    };
    let prepared = Some(Prepared::Execute { handle });
    Ok(Request { call, tag: None, rewritten: None, prepared })
}

/// The payload with `sql` as the value of the statement parameter.
fn replaced(payload: &[u8], statement: &Raw, sql: &str) -> Vec<u8> {
    let (start, end) = statement.span;
    let value = value_bytes(statement.plp, &utf16_bytes(sql));
    [&payload[..start], &value[..], &payload[end..]].concat()
}

fn param(raw: Raw) -> MssqlParam {
    let value = match (raw.text, raw.value) {
        (Some(text), _) => Some(Body::Text(text)),
        (None, value) => value.map(|v| Body::from_bytes(&v)),
    };
    let mut info = vec![raw.flags];
    info.extend(raw.info);
    MssqlParam { name: raw.name, type_info: Body::from_bytes(&info), value }
}

/// The value of an `nvarchar` parameter with its length prefix, as a driver writes it.
fn value_bytes(plp: bool, data: &[u8]) -> Vec<u8> {
    if !plp {
        return [&u16::try_from(data.len()).unwrap_or(u16::MAX).to_le_bytes()[..], data].concat();
    }
    let mut out = (data.len() as u64).to_le_bytes().to_vec();
    if !data.is_empty() {
        out.extend(u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(data);
    }
    out.extend(0u32.to_le_bytes());
    out
}

/// Removes the first `/*reproit:<op>*/` comment (also `/* reproit:op=<op> */`) and one space
/// after it, and returns the op ID. A comment with an op ID that is not valid stays in the SQL.
#[must_use]
pub fn strip_mssql_tag(sql: &str) -> (Option<OpId>, String) {
    strip_comment(sql, true, |text| {
        let id = text.trim().strip_prefix("reproit:")?.trim();
        OpId::try_from(id.strip_prefix("op=").map_or(id, str::trim).to_owned()).ok()
    })
}

pub(crate) fn utf16(bytes: &[u8]) -> Result<String, ProxyError> {
    let bad = || ProxyError::Malformed("mssql UTF-16 text");
    if !bytes.len().is_multiple_of(2) {
        return Err(bad());
    }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16(&units).map_err(|_| bad())
}

fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn rest(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or_default()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ProxyError> {
        let end = self.pos.checked_add(len).ok_or(ProxyError::Malformed("mssql request"))?;
        let head = self.buf.get(self.pos..end).ok_or(ProxyError::Malformed("mssql request"))?;
        self.pos = end;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ProxyError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ProxyError> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, ProxyError> {
        self.take(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn utf16(&mut self, chars: usize) -> Result<String, ProxyError> {
        utf16(self.take(chars * 2)?)
    }

    fn param(&mut self) -> Result<Raw, ProxyError> {
        let chars = usize::from(self.u8()?);
        let name = self.utf16(chars)?;
        let flags = self.u8()?;
        let info_at = self.pos;
        let ty = self.u8()?;
        let shape = shape(ty).ok_or(ProxyError::Unsupported("mssql parameter type"))?;
        let (mut plp, mut max) = (false, 0);
        match shape {
            Shape::Fixed(_) => {}
            Shape::Byte(info) => {
                self.take(info)?;
            }
            Shape::UShort(collation) => {
                max = self.u16()?;
                plp = max == 0xFFFF;
                if collation {
                    self.take(5)?;
                }
            }
            Shape::Xml => {
                plp = true;
                if self.u8()? != 0 {
                    for _ in 0..2 {
                        let n = usize::from(self.u8()?);
                        self.take(n * 2)?;
                    }
                    let n = usize::from(self.u16()?);
                    self.take(n * 2)?;
                }
            }
        }
        let info = self.buf[info_at..self.pos].to_vec();
        let start = self.pos;
        let value = match shape {
            Shape::Fixed(0) => None,
            Shape::Fixed(n) => Some(self.take(n)?.to_vec()),
            Shape::Byte(_) => match self.u8()? {
                0 => None,
                n => Some(self.take(usize::from(n))?.to_vec()),
            },
            Shape::UShort(_) | Shape::Xml if plp => self.plp()?,
            Shape::UShort(_) | Shape::Xml => match self.u16()? {
                0xFFFF => None,
                n => Some(self.take(usize::from(n))?.to_vec()),
            },
        };
        let _ = max;
        let wide = matches!(ty, NVARCHAR | NCHAR);
        let text = value.as_deref().filter(|_| wide).and_then(|v| utf16(v).ok());
        Ok(Raw { name, flags, info, value, text, plp, span: (start, self.pos) })
    }

    /// A partially length-prefixed value: chunks up to a zero-length chunk.
    fn plp(&mut self) -> Result<Option<Vec<u8>>, ProxyError> {
        let total = self.take(8)?;
        let total = u64::from_le_bytes(total.try_into().unwrap_or([0; 8]));
        if total == PLP_NULL {
            return Ok(None);
        }
        if total != PLP_UNKNOWN && usize::try_from(total).map_or(true, |n| n > self.rest().len()) {
            return Err(ProxyError::Malformed("mssql PLP length"));
        }
        let mut out = Vec::new();
        loop {
            let len =
                usize::try_from(self.u32()?).map_err(|_| ProxyError::Malformed("mssql PLP"))?;
            if len == 0 {
                let whole = total == PLP_UNKNOWN || total == out.len() as u64;
                return whole.then_some(Some(out)).ok_or(ProxyError::Malformed("mssql PLP length"));
            }
            out.extend_from_slice(self.take(len)?);
        }
    }
}

enum Shape {
    Fixed(usize),
    /// A one-byte length before the value, and this many bytes of type information.
    Byte(usize),
    /// A two-byte maximum length, with a collation for character types.
    UShort(bool),
    Xml,
}

fn shape(ty: u8) -> Option<Shape> {
    Some(match ty {
        0x1F => Shape::Fixed(0),
        0x30 | 0x32 => Shape::Fixed(1),
        0x34 => Shape::Fixed(2),
        0x38 | 0x3A | 0x3B | 0x7A => Shape::Fixed(4),
        0x3C | 0x3D | 0x3E | 0x7F => Shape::Fixed(8),
        0x24 | 0x26 | 0x68 | 0x6D | 0x6E | 0x6F | 0x29 | 0x2A | 0x2B => Shape::Byte(1),
        0x28 => Shape::Byte(0),
        0x6A | 0x6C => Shape::Byte(3),
        0xA5 | 0xAD => Shape::UShort(false),
        0xA7 | 0xAF | NVARCHAR | NCHAR => Shape::UShort(true),
        0xF1 => Shape::Xml,
        _ => return None,
    })
}
