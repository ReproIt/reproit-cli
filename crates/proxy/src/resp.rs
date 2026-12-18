//! RESP2 and RESP3 framing. Client commands are arrays of bulk strings or inline lines. Server
//! replies use the full RESP3 grammar, and record mode needs only where each reply ends, so the
//! reply parser counts elements instead of building values.

use reproit_record::RedisValue;

use crate::{MAX_FRAME_BYTES, Parsed, ProxyError, check_size};

/// The kind of a complete server frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyFrame {
    /// A reply to a command, maybe with attribute frames before it.
    Reply,
    /// An out-of-band push (`>`), which has no command.
    Push,
}

/// The arguments of one client command, the name first.
pub type Command = Vec<Vec<u8>>;

/// Finds the end of one complete server frame at the start of `buf`.
///
/// # Errors
/// The bytes are not RESP, use streamed aggregates, or declare a size over the frame limit.
pub fn reply_frame(buf: &[u8]) -> Result<Option<(ReplyFrame, usize)>, ProxyError> {
    let Some(&first) = buf.first() else { return Ok(None) };
    let mut pos = 0;
    // Elements still to read. Aggregates add their children, so one loop walks any nesting.
    let mut pending: usize = 1;
    while pending > 0 {
        let Some(((kind, line), next)) = header(buf, pos)? else { return Ok(None) };
        pos = next;
        pending -= 1;
        let children = match kind {
            b'+' | b'-' | b':' | b'_' | b',' | b'#' | b'(' => 0,
            b'$' | b'!' | b'=' => {
                let Some(len) = blob_len(line)? else { continue };
                if buf.len() < pos + len + 2 {
                    return Ok(None);
                }
                if &buf[pos + len..pos + len + 2] != b"\r\n" {
                    return Err(ProxyError::Malformed("blob end"));
                }
                pos += len + 2;
                0
            }
            b'*' | b'~' | b'>' => count(line)?,
            b'%' => count(line)?.saturating_mul(2),
            // Attributes come before the element they describe, which is still to read.
            b'|' => count(line)?.saturating_mul(2).saturating_add(1),
            _ => return Err(ProxyError::Malformed("resp type")),
        };
        pending = pending.saturating_add(children);
        check_size(pending)?;
    }
    let kind = if first == b'>' { ReplyFrame::Push } else { ReplyFrame::Reply };
    Ok(Some((kind, pos)))
}

/// Parses one client command at the start of `buf`. An empty command (`*0` or a blank inline
/// line) gives no arguments: Redis sends no reply to it.
///
/// # Errors
/// The array holds something other than bulk strings, or a size is over the frame limit.
pub fn parse_command(buf: &[u8]) -> Result<Option<(Command, usize)>, ProxyError> {
    let Some(&first) = buf.first() else { return Ok(None) };
    if first != b'*' {
        return Ok(inline_command(buf));
    }
    let Some(((_, line), mut pos)) = header(buf, 0)? else { return Ok(None) };
    let Some(arg_count) = blob_len(line)? else { return Ok(Some((Vec::new(), pos))) };
    let mut args = Vec::with_capacity(arg_count.min(1024));
    for _ in 0..arg_count {
        let Some(((kind, line), next)) = header(buf, pos)? else { return Ok(None) };
        let (b'$', Some(len)) = (kind, blob_len(line)?) else {
            return Err(ProxyError::Malformed("command argument"));
        };
        if buf.len() < next + len + 2 {
            return Ok(None);
        }
        args.push(buf[next..next + len].to_vec());
        pos = next + len + 2;
    }
    Ok(Some((args, pos)))
}

fn inline_command(buf: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
    let end = buf.iter().position(|&b| b == b'\n')?;
    let args = buf[..end]
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    Some((args, end + 1))
}

/// Encodes a command as an array of bulk strings.
#[must_use]
pub fn encode_command(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Encodes an answer value. Null is `$-1` in RESP2 and `_` in RESP3.
#[must_use]
pub fn encode_value(value: &RedisValue, resp3: bool) -> Vec<u8> {
    let mut out = Vec::new();
    write_value(value, resp3, &mut out);
    out
}

fn write_value(value: &RedisValue, resp3: bool, out: &mut Vec<u8>) {
    match value {
        RedisValue::Simple(text) => push_line(out, b'+', &one_line(text)),
        RedisValue::Error(text) => push_line(out, b'-', &one_line(text)),
        RedisValue::Int(int) => push_line(out, b':', &int.to_string()),
        RedisValue::Bulk(bytes) => {
            push_line(out, b'$', &bytes.len().to_string());
            out.extend_from_slice(bytes);
            out.extend_from_slice(b"\r\n");
        }
        RedisValue::Null if resp3 => out.extend_from_slice(b"_\r\n"),
        RedisValue::Null => out.extend_from_slice(b"$-1\r\n"),
        RedisValue::Array(items) => {
            push_line(out, b'*', &items.len().to_string());
            for item in items {
                write_value(item, resp3, out);
            }
        }
    }
}

/// A simple string or error cannot hold a line break.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn push_line(out: &mut Vec<u8>, kind: u8, text: &str) {
    out.push(kind);
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// The type byte, the line after it, and the position after its CRLF. `None` until the line is
/// complete. An empty line has no type byte, and either peer can send one, so it is an error.
fn header(buf: &[u8], pos: usize) -> Parsed<(u8, &[u8])> {
    let Some(rest) = buf.get(pos..) else { return Ok(None) };
    let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else { return Ok(None) };
    if end == 0 {
        return Err(ProxyError::Malformed("empty resp line"));
    }
    Ok(Some(((rest[0], &rest[1..end]), pos + end + 2)))
}

/// A length that may be -1 (null): `None` for null.
fn blob_len(line: &[u8]) -> Result<Option<usize>, ProxyError> {
    let value: i64 = std::str::from_utf8(line)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(ProxyError::Malformed("resp length"))?;
    if value == -1 {
        return Ok(None);
    }
    let len = usize::try_from(value).map_err(|_| ProxyError::Malformed("resp length"))?;
    check_size(len)?;
    Ok(Some(len))
}

/// An aggregate count. Null aggregates (-1) have no children.
fn count(line: &[u8]) -> Result<usize, ProxyError> {
    Ok(blob_len(line)?.unwrap_or(0).min(MAX_FRAME_BYTES))
}
