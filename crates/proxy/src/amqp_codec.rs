//! AMQP 0-9-1 framing, field tables, and the few methods the proxy reads or writes.
//!
//! Every parser is sync and takes bytes, so tests drive it without sockets.

use crate::{Parsed, ProxyError, check_size};

/// What the client sends first, before any frame.
pub const AMQP_HEADER: &[u8; 8] = b"AMQP\x00\x00\x09\x01";

const FRAME_END: u8 = 0xCE;
const FRAME_HEAD: usize = 7;

pub const METHOD: u8 = 1;
pub const HEADER: u8 = 2;
pub const BODY: u8 = 3;
pub const HEARTBEAT: u8 = 8;

/// One frame. `payload` borrows from the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmqpFrame<'a> {
    pub kind: u8,
    pub channel: u16,
    pub payload: &'a [u8],
}

/// Takes the first frame of `buf`. A frame over the size limit, a bad end byte, or an unknown
/// type is an error, so the proxy fails open on it.
///
/// # Errors
/// `Malformed` for a bad type or end byte, `TooLarge` over the frame limit.
pub fn amqp_frame(buf: &[u8]) -> Parsed<AmqpFrame<'_>> {
    let Some(&kind) = buf.first() else { return Ok(None) };
    if !matches!(kind, METHOD | HEADER | BODY | HEARTBEAT) {
        return Err(ProxyError::Malformed("unknown amqp frame type"));
    }
    if buf.len() < FRAME_HEAD {
        return Ok(None);
    }
    let channel = u16::from_be_bytes([buf[1], buf[2]]);
    let size = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]) as usize;
    check_size(size)?;
    let total = FRAME_HEAD + size + 1;
    if buf.len() < total {
        return Ok(None);
    }
    if buf[total - 1] != FRAME_END {
        return Err(ProxyError::Malformed("bad amqp frame end"));
    }
    Ok(Some((AmqpFrame { kind, channel, payload: &buf[FRAME_HEAD..total - 1] }, total)))
}

/// # Panics
/// Never for a payload under the 4 GiB frame field, which every caller keeps.
#[must_use]
pub fn encode_amqp_frame(kind: u8, channel: u16, payload: &[u8]) -> Vec<u8> {
    let size = u32::try_from(payload.len()).expect("a frame payload fits in u32");
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEAD + 1);
    out.push(kind);
    out.extend_from_slice(&channel.to_be_bytes());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(payload);
    out.push(FRAME_END);
    out
}

/// A method frame: class and method ids, then the arguments.
#[must_use]
pub fn amqp_method(channel: u16, class: u16, method: u16, args: &[u8]) -> Vec<u8> {
    let mut payload = [class.to_be_bytes(), method.to_be_bytes()].concat();
    payload.extend_from_slice(args);
    encode_amqp_frame(METHOD, channel, &payload)
}

/// Splits a method payload into class id, method id, and arguments.
pub(crate) fn split_method(payload: &[u8]) -> Result<(u16, u16, &[u8]), ProxyError> {
    let mut r = Reader::new(payload);
    let (class, method) = (r.u16()?, r.u16()?);
    Ok((class, method, r.rest()))
}

/// Reads big-endian values and AMQP strings from a payload.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

const SHORT: ProxyError = ProxyError::Malformed("amqp payload too short");

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8], ProxyError> {
        let end = self.pos.checked_add(len).filter(|end| *end <= self.buf.len()).ok_or(SHORT)?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, ProxyError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, ProxyError> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().map_err(|_| SHORT)?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, ProxyError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().map_err(|_| SHORT)?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, ProxyError> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().map_err(|_| SHORT)?))
    }

    pub(crate) fn shortstr(&mut self) -> Result<String, ProxyError> {
        let len = usize::from(self.u8()?);
        Ok(String::from_utf8_lossy(self.take(len)?).into_owned())
    }

    /// A u32 length, then that many bytes. The length is checked against what is left.
    fn sized(&mut self) -> Result<&'a [u8], ProxyError> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

/// The arguments of `Basic.Publish`: exchange and routing key.
pub(crate) fn publish_args(args: &[u8]) -> Result<(String, String), ProxyError> {
    let mut r = Reader::new(args);
    r.u16()?;
    Ok((r.shortstr()?, r.shortstr()?))
}

/// The size and headers of a content header frame, from its payload.
pub(crate) struct ContentHeader {
    pub(crate) class: u16,
    pub(crate) body_size: u64,
    pub(crate) headers: Vec<(String, String)>,
}

/// Reads the properties in flag order (bit 15 down). Only the headers table is kept.
pub(crate) fn content_header(payload: &[u8]) -> Result<ContentHeader, ProxyError> {
    let mut r = Reader::new(payload);
    let class = r.u16()?;
    r.u16()?;
    let body_size = r.u64()?;
    let flags = r.u16()?;
    if flags & 1 != 0 {
        return Err(ProxyError::Unsupported("amqp property flag continuation"));
    }
    let mut headers = Vec::new();
    for bit in (2..=15).rev() {
        if flags & (1 << bit) == 0 {
            continue;
        }
        match bit {
            13 => headers = decode_amqp_headers(r.sized()?)?,
            // delivery-mode, priority
            12 | 11 => drop(r.u8()?),
            // timestamp
            6 => drop(r.u64()?),
            // The rest are short strings.
            _ => drop(r.shortstr()?),
        }
    }
    Ok(ContentHeader { class, body_size, headers })
}

/// The frame a broker sends to confirm (`ack`) or refuse a publish, for one delivery tag.
#[must_use]
pub fn confirm_frame(channel: u16, tag: u64, ack: bool) -> Vec<u8> {
    let method = if ack { 80 } else { 120 };
    amqp_method(channel, 60, method, &[&tag.to_be_bytes()[..], &[0]].concat())
}

/// True when `wire` is a `Basic.Nack` method frame.
pub(crate) fn is_nack(wire: &[u8]) -> bool {
    let Ok(Some((frame, _))) = amqp_frame(wire) else { return false };
    frame.kind == METHOD && matches!(split_method(frame.payload), Ok((60, 120, _)))
}

/// A value to encode in a field table. The proxy writes only a few, for the server properties.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmqpField<'a> {
    Bool(bool),
    Str(&'a str),
    Table(Vec<(&'a str, AmqpField<'a>)>),
}

/// Encodes a field table with its u32 length.
///
/// # Panics
/// Never for a table under 4 GiB, which every caller keeps.
#[must_use]
pub fn encode_amqp_table(entries: &[(&str, AmqpField<'_>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in entries {
        body.push(u8::try_from(name.len()).expect("a field name fits a short string"));
        body.extend_from_slice(name.as_bytes());
        match value {
            AmqpField::Bool(flag) => body.extend_from_slice(&[b't', u8::from(*flag)]),
            AmqpField::Str(text) => {
                body.push(b'S');
                body.extend_from_slice(&u32::try_from(text.len()).expect("small").to_be_bytes());
                body.extend_from_slice(text.as_bytes());
            }
            AmqpField::Table(inner) => {
                body.push(b'F');
                body.extend_from_slice(&encode_amqp_table(inner));
            }
        }
    }
    let mut out = u32::try_from(body.len()).expect("a table fits in u32").to_be_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

/// Decodes a field table (without its length prefix) into text pairs. Strings and bytes are
/// lossy UTF-8, numbers and booleans are text, and nested tables and arrays are a marker.
///
/// # Errors
/// `Malformed` for a truncated entry or an unknown value type.
pub fn decode_amqp_headers(table: &[u8]) -> Result<Vec<(String, String)>, ProxyError> {
    let mut r = Reader::new(table);
    let mut out = Vec::new();
    while !r.rest().is_empty() {
        let name = r.shortstr()?;
        let kind = r.u8()?;
        out.push((name, field_text(&mut r, kind)?));
    }
    Ok(out)
}

fn field_text(r: &mut Reader<'_>, kind: u8) -> Result<String, ProxyError> {
    fn int<const N: usize>(r: &mut Reader<'_>) -> Result<[u8; N], ProxyError> {
        r.take(N)?.try_into().map_err(|_| SHORT)
    }
    Ok(match kind {
        b't' => (r.u8()? != 0).to_string(),
        b'b' => i8::from_be_bytes(int(r)?).to_string(),
        b'B' => r.u8()?.to_string(),
        b's' => i16::from_be_bytes(int(r)?).to_string(),
        b'u' => r.u16()?.to_string(),
        b'I' => i32::from_be_bytes(int(r)?).to_string(),
        b'i' => r.u32()?.to_string(),
        b'l' => i64::from_be_bytes(int(r)?).to_string(),
        b'f' => f32::from_be_bytes(int(r)?).to_string(),
        b'd' => f64::from_be_bytes(int(r)?).to_string(),
        b'T' => r.u64()?.to_string(),
        b'D' => {
            let scale = r.u8()?;
            let value = r.u32()?;
            if scale == 0 { value.to_string() } else { format!("{value}e-{scale}") }
        }
        b'S' | b'x' => String::from_utf8_lossy(r.sized()?).into_owned(),
        b'A' => {
            r.sized()?;
            "[array]".to_owned()
        }
        b'F' => {
            r.sized()?;
            "[table]".to_owned()
        }
        b'V' => String::new(),
        _ => return Err(ProxyError::Malformed("unknown amqp field type")),
    })
}
