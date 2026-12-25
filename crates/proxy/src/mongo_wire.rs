//! MongoDB framing and the command rules of the proxy. A message has a 16-byte header (length,
//! requestID, responseTo, opCode). Commands are `OP_MSG`. Drivers send the first `hello` as a
//! legacy `OP_QUERY`, and the server answers it with `OP_REPLY`. An `OP_MSG` checksum is not
//! verified (TCP and TLS check the bytes), and a message that the proxy writes has none.

use bson::raw::{CStr, RawArrayBuf, RawBsonRef, RawDocument, RawDocumentBuf};
use bson::rawdoc;
use reproit_record::{Body, Call, OpId};

use crate::mongo_bson::{bad, mask_object_ids, raw, without};
use crate::{Parsed, ProxyError, check_size};

pub const OP_REPLY: i32 = 1;
pub const OP_QUERY: i32 = 2004;
pub const OP_MSG: i32 = 2013;
const CHECKSUM: u32 = 1;
pub const MORE_TO_COME: u32 = 1 << 1;
pub const EXHAUST_ALLOWED: u32 = 1 << 16;

/// Fields that change in every process or run, so they stay out of a call key.
const VOLATILE: &[&str] =
    &["$db", "lsid", "$clusterTime", "txnNumber", "$readPreference", "recoveryToken"];

/// Fields that a `hello` reply must not give the app: member lists would let a driver go around
/// the proxy, compression would hide the commands, and `topologyVersion` starts streaming
/// (exhaust) monitoring.
pub const TOPOLOGY: &[&str] =
    &["hosts", "passives", "arbiters", "primary", "me", "compression", "topologyVersion"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub request_id: i32,
    pub response_to: i32,
    pub op_code: i32,
}

fn le_i32(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn le_len(bytes: &[u8], at: usize) -> Result<usize, ProxyError> {
    le_i32(bytes, at).and_then(|n| usize::try_from(n).ok()).ok_or(ProxyError::Malformed("length"))
}

/// The document at the start of `bytes`.
fn doc_at(bytes: &[u8]) -> Result<&RawDocument, ProxyError> {
    raw(bytes.get(..le_len(bytes, 0)?).ok_or(ProxyError::Malformed("bson length"))?)
}

/// A NUL-terminated name at the start of `bytes`, and its length with the NUL.
fn cstr(bytes: &[u8]) -> Result<(&str, usize), ProxyError> {
    let end = bytes.iter().position(|b| *b == 0).ok_or(ProxyError::Malformed("name"))?;
    Ok((std::str::from_utf8(&bytes[..end]).map_err(bad)?, end + 1))
}

/// The header of the first message in `buf` and the message length, when all of it is there.
///
/// # Errors
/// The length is under 16 bytes or over the frame limit.
pub fn mongo_message(buf: &[u8]) -> Parsed<Header> {
    let Some(len) = le_i32(buf, 0) else { return Ok(None) };
    let len = usize::try_from(len).ok().filter(|len| *len >= 16);
    let len = len.ok_or(ProxyError::Malformed("mongo message length"))?;
    check_size(len)?;
    match (le_i32(buf, 4), le_i32(buf, 8), le_i32(buf, 12)) {
        (Some(request_id), Some(response_to), Some(op_code)) if buf.len() >= len => {
            Ok(Some((Header { request_id, response_to, op_code }, len)))
        }
        _ => Ok(None),
    }
}

/// A kind 1 section: a name, such as `documents`, and its documents.
pub type Sequence<'a> = (&'a str, Vec<&'a RawDocument>);

/// An `OP_MSG`: its flags, the body (kind 0 section), and the document sequences (kind 1).
#[derive(Debug, PartialEq)]
pub struct OpMsg<'a> {
    pub flags: u32,
    pub body: &'a RawDocument,
    pub sequences: Vec<Sequence<'a>>,
}

/// Parses one complete `OP_MSG`, header included.
///
/// # Errors
/// An unknown required flag (bits 0 to 15), a bad section, or not exactly one body.
pub fn parse_op_msg(msg: &[u8]) -> Result<OpMsg<'_>, ProxyError> {
    let flags = le_i32(msg, 16).ok_or(ProxyError::Malformed("OP_MSG flags"))?.cast_unsigned();
    if flags & 0xFFFF & !(CHECKSUM | MORE_TO_COME) != 0 {
        return Err(ProxyError::Unsupported("OP_MSG flag"));
    }
    let end = msg.len().checked_sub(if flags & CHECKSUM == 0 { 0 } else { 4 });
    let end = end.filter(|end| *end >= 20).ok_or(ProxyError::Malformed("OP_MSG length"))?;
    let (mut body, mut sequences, mut pos) = (None, Vec::new(), 20);
    while pos < end {
        let rest = &msg[pos + 1..end];
        let size = le_len(rest, 0)?;
        let section =
            rest.get(..size).filter(|_| size >= 5).ok_or(ProxyError::Malformed("OP_MSG"))?;
        match msg[pos] {
            0 if body.is_none() => body = Some(raw(section)?),
            1 => {
                let (name, mut at) = cstr(&section[4..])?;
                let mut docs = Vec::new();
                while 4 + at < size {
                    let doc = doc_at(&section[4 + at..])?;
                    at += doc.as_bytes().len();
                    docs.push(doc);
                }
                sequences.push((name, docs));
            }
            _ => return Err(ProxyError::Malformed("OP_MSG section")),
        }
        pos += 1 + size;
    }
    let body = body.ok_or(ProxyError::Malformed("OP_MSG without a body"))?;
    Ok(OpMsg { flags, body, sequences })
}

fn frame(head: Header, parts: &[&[u8]]) -> Vec<u8> {
    let len = 16 + parts.iter().map(|part| part.len()).sum::<usize>();
    let len = u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes();
    let [id, to, op] = [head.request_id, head.response_to, head.op_code].map(i32::to_le_bytes);
    [&len[..], &id, &to, &op].into_iter().chain(parts.iter().copied()).flatten().copied().collect()
}

/// Encodes an `OP_MSG` without a checksum.
#[must_use]
pub fn encode_op_msg(head: Header, flags: u32, body: &[u8], sequences: &[Sequence<'_>]) -> Vec<u8> {
    let mut sections = [&(flags & !CHECKSUM).to_le_bytes()[..], &[0], body].concat();
    for (name, docs) in sequences {
        let size = 5 + name.len() + docs.iter().map(|doc| doc.as_bytes().len()).sum::<usize>();
        sections.push(1);
        sections.extend(u32::try_from(size).unwrap_or(u32::MAX).to_le_bytes());
        sections.extend([name.as_bytes(), &[0]].concat());
        sections.extend(docs.iter().flat_map(|doc| doc.as_bytes()));
    }
    frame(Header { op_code: OP_MSG, ..head }, &[&sections])
}

/// A legacy `OP_QUERY`: the database of `<db>.$cmd` and the query document.
pub(crate) fn parse_op_query(msg: &[u8]) -> Result<(&str, &RawDocument), ProxyError> {
    let (name, len) = cstr(msg.get(20..).ok_or(ProxyError::Malformed("OP_QUERY"))?)?;
    let db = name.strip_suffix(".$cmd").ok_or(ProxyError::Unsupported("legacy query"))?;
    Ok((db, doc_at(msg.get(20 + len + 8..).ok_or(ProxyError::Malformed("OP_QUERY"))?)?))
}

/// The reply document of an `OP_MSG` or an `OP_REPLY`.
///
/// # Errors
/// Another opcode, a streamed (`moreToCome`) reply, or a bad message.
pub fn reply_doc(msg: &[u8], op_code: i32) -> Result<&RawDocument, ProxyError> {
    match op_code {
        OP_MSG => match parse_op_msg(msg)? {
            reply if reply.flags & MORE_TO_COME == 0 => Ok(reply.body),
            _ => Err(ProxyError::Unsupported("streamed mongo reply")),
        },
        OP_REPLY if le_i32(msg, 32) == Some(1) => doc_at(msg.get(36..).unwrap_or_default()),
        _ => Err(ProxyError::Unsupported("mongo reply")),
    }
}

/// A reply with one document: `OP_MSG`, or `OP_REPLY` for a legacy `OP_QUERY`.
#[must_use]
pub fn encode_reply(op_code: i32, request_id: i32, response_to: i32, doc: &[u8]) -> Vec<u8> {
    let head = Header { request_id, response_to, op_code };
    if op_code == OP_MSG {
        return encode_op_msg(head, 0, doc, &[]);
    }
    // responseFlags, cursorID, and startingFrom are zero, and numberReturned is 1.
    frame(head, &[&[0; 16], &1i32.to_le_bytes(), doc])
}

/// How the proxy treats a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    /// An app command: recorded and matched in order.
    App,
    /// Connection setup and monitoring, which any connection may repeat.
    Support,
    /// `hello` or `isMaster`: support, and its reply loses the `TOPOLOGY` fields.
    Hello,
    /// A login: never recorded (it holds password proofs) and never replayed.
    Auth,
}

/// What the proxy reads from one command.
#[derive(Debug, PartialEq)]
pub struct Command {
    pub call: Call,
    pub kind: CommandKind,
    pub tag: Option<OpId>,
    /// The body without the tag `comment`, when the command had one.
    pub stripped: Option<RawDocumentBuf>,
}

/// The op ID in a `comment` value: `reproit:<op>`, or `/*reproit:<op>*/` and any text after
/// it, which is what the SDK helper `tagSql("")` gives.
#[must_use]
pub fn comment_tag(comment: &str) -> Option<OpId> {
    let op = match comment.strip_prefix("/*reproit:") {
        Some(rest) => rest.split_once("*/")?.0,
        None => comment.strip_prefix("reproit:")?,
    };
    OpId::try_from(op.to_owned()).ok()
}

/// Reads a command body. `db` is given for `OP_QUERY`, else it comes from `$db`.
///
/// # Errors
/// The body has a bad element, is empty, or has no `$db`.
pub fn read_command(
    db: Option<&str>,
    body: &RawDocument,
    sequences: &[Sequence<'_>],
) -> Result<Command, ProxyError> {
    body.iter().try_for_each(|element| element.map(drop)).map_err(bad)?;
    let name = body.iter().next().ok_or(ProxyError::Malformed("empty command"))?.map_err(bad)?.0;
    let name = name.as_str();
    let kind = match name.to_ascii_lowercase().as_str() {
        "hello" | "ismaster" => CommandKind::Hello,
        "saslstart" | "saslcontinue" | "authenticate" | "getnonce" => CommandKind::Auth,
        "ping" | "buildinfo" | "endsessions" | "getlasterror" | "getparameter" | "hostinfo"
        | "connectionstatus" | "logout" => CommandKind::Support,
        _ => CommandKind::App,
    };
    let text = |key| body.get(key).ok().flatten().and_then(RawBsonRef::as_str);
    let db = db.or_else(|| text("$db")).ok_or(ProxyError::Malformed("command without $db"))?;
    let tag = text("comment").and_then(comment_tag);
    let stripped = tag.as_ref().map(|_| without(body, &["comment"])).transpose()?;
    // Support commands carry per-connection data (driver metadata, session IDs), and any
    // recorded reply serves them, so their key is only the database and the command name. The
    // reply to `getParameter` depends on the parameters that it names.
    let doc = match kind {
        _ if name.eq_ignore_ascii_case("getparameter") => key_doc(body, tag.is_some(), sequences)?,
        CommandKind::App => key_doc(body, tag.is_some(), sequences)?,
        _ => RawDocumentBuf::new(),
    };
    let command = if kind == CommandKind::Hello { "hello" } else { name };
    let (db, command, doc) = (db.to_owned(), command.to_owned(), Body::from_bytes(doc.as_bytes()));
    Ok(Command { call: Call::Mongo { db, command, doc }, kind, tag, stripped })
}

/// The command as the call key sees it: no volatile fields, no tag, no `afterClusterTime`,
/// document sequences as arrays (as if sent in the body), and every `ObjectId` zeroed.
fn key_doc(
    body: &RawDocument,
    tagged: bool,
    seqs: &[Sequence<'_>],
) -> Result<RawDocumentBuf, ProxyError> {
    let mut doc = RawDocumentBuf::new();
    for element in body {
        match element.map_err(bad)? {
            (name, _) if VOLATILE.contains(&name.as_str()) || (tagged && name == "comment") => {}
            (name, RawBsonRef::Document(inner)) if name == "readConcern" => {
                let inner = without(inner, &["afterClusterTime"])?;
                if inner.as_bytes().len() > 5 {
                    doc.append(name, inner);
                }
            }
            (name, value) => doc.append(name, value),
        }
    }
    for (name, docs) in seqs {
        let array: RawArrayBuf = docs.iter().copied().map(RawBsonRef::Document).collect();
        doc.append(<&CStr>::try_from(*name).map_err(bad)?, array);
    }
    mask_object_ids(&doc, 0)
}

/// The `hello` reply of replay when it has no recorded one: a standalone primary of
/// MongoDB 8.0 (wire version 25), so that the driver connects directly.
#[must_use]
pub fn neutral_hello() -> Vec<u8> {
    let doc = rawdoc! {
        "helloOk": true, "ismaster": true, "isWritablePrimary": true,
        "maxBsonObjectSize": 16_777_216, "maxMessageSizeBytes": 48_000_000,
        "maxWriteBatchSize": 100_000, "logicalSessionTimeoutMinutes": 30,
        "minWireVersion": 0, "maxWireVersion": 25, "readOnly": false, "ok": 1.0,
    };
    doc.into_bytes()
}

/// `{ok: 1}`, or a command error when `error` is set.
#[must_use]
pub fn status_reply(error: Option<(i32, &str, &str)>) -> Vec<u8> {
    let doc = match error {
        None => rawdoc! {"ok": 1.0},
        Some((code, name, errmsg)) => {
            rawdoc! {"ok": 0.0, "errmsg": errmsg, "code": code, "codeName": name}
        }
    };
    doc.into_bytes()
}
