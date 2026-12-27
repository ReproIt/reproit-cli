//! NATS client protocol framing: the line verbs, `PUB` and `HPUB` from the app, `MSG` and `HMSG`
//! from the server, header blocks, and subject wildcards. Everything here is sync and pure.

use reproit_record::{Body, Call, OpId};

use crate::{Parsed, ProxyError, check_size, decimal};

/// The longest protocol line. `CONNECT` can hold a JWT, so this is well over a normal line.
const MAX_LINE: usize = 64 * 1024;
const CRLF: &[u8] = b"\r\n";
const HEADER_VERSION: &[u8] = b"NATS/1.0";
/// An outbound publish: `PUB` or `HPUB`. `header_block` is empty for `PUB`, else the raw block
/// that starts with `NATS/1.0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publish {
    pub subject: String,
    pub reply_to: Option<String>,
    pub header_block: Vec<u8>,
    pub payload: Vec<u8>,
}

/// A message from the server: `MSG` or `HMSG`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub subject: String,
    pub sid: String,
    pub reply_to: Option<String>,
    pub header_block: Vec<u8>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Connect {
        verbose: bool,
    },
    Ping,
    Pong,
    Sub {
        subject: String,
        sid: String,
    },
    /// `limited` is true when the `UNSUB` has a max count, so the subscription lives on.
    Unsub {
        sid: String,
        limited: bool,
    },
    Pub(Publish),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerFrame {
    Info { tls_required: bool },
    Ping,
    Pong,
    Ok,
    Err,
    Msg(Delivery),
}

impl Publish {
    /// The `Name: value` lines of the header block. The status line is not a header.
    #[must_use]
    pub fn headers(&self) -> Vec<(String, String)> {
        parse_headers(&self.header_block)
    }

    /// The op ID from the `x-reproit-op` or `reproit-op` header, when it is valid.
    #[must_use]
    pub fn op_tag(&self) -> Option<OpId> {
        crate::header_op(&self.headers())
    }

    #[must_use]
    pub fn call(&self) -> Call {
        Call::Nats {
            subject: self.subject.clone(),
            headers: self.headers(),
            payload: Body::from_bytes(&self.payload),
            request: self.reply_to.is_some(),
        }
    }
}

#[must_use]
pub fn parse_headers(block: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(block);
    text.split("\r\n")
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// Parses the first frame the app sends.
///
/// # Errors
/// The bytes are not NATS client protocol, or a size is over the frame limit.
pub fn parse_client(buf: &[u8]) -> Parsed<ClientFrame> {
    let Some((line, line_len)) = split_line(buf)? else { return Ok(None) };
    let mut words = line.split_ascii_whitespace();
    let verb = words.next().ok_or(ProxyError::Malformed("empty line"))?.to_ascii_uppercase();
    let args: Vec<&str> = words.collect();
    let frame = match (verb.as_str(), args.as_slice()) {
        ("PING", []) => ClientFrame::Ping,
        ("PONG", []) => ClientFrame::Pong,
        ("CONNECT", _) => {
            let json = line.trim_start()[verb.len()..].trim();
            ClientFrame::Connect { verbose: top_level_true(json, "verbose") }
        }
        ("SUB", [subject, sid] | [subject, _, sid]) => {
            ClientFrame::Sub { subject: (*subject).to_owned(), sid: (*sid).to_owned() }
        }
        ("UNSUB", [sid]) => ClientFrame::Unsub { sid: (*sid).to_owned(), limited: false },
        ("UNSUB", [sid, _]) => ClientFrame::Unsub { sid: (*sid).to_owned(), limited: true },
        ("PUB" | "HPUB", _) => return parse_pub(buf, line_len, verb == "HPUB", &args),
        _ => return Err(ProxyError::Malformed("unknown NATS client verb")),
    };
    Ok(Some((frame, line_len)))
}

/// Parses the first frame the server sends.
///
/// # Errors
/// The bytes are not NATS server protocol, or a size is over the frame limit.
pub fn parse_server(buf: &[u8]) -> Parsed<ServerFrame> {
    let Some((line, line_len)) = split_line(buf)? else { return Ok(None) };
    let mut words = line.split_ascii_whitespace();
    let verb = words.next().ok_or(ProxyError::Malformed("empty line"))?.to_ascii_uppercase();
    let args: Vec<&str> = words.collect();
    let frame = match (verb.as_str(), args.as_slice()) {
        ("PING", []) => ServerFrame::Ping,
        ("PONG", []) => ServerFrame::Pong,
        ("+OK", []) => ServerFrame::Ok,
        ("-ERR", _) => ServerFrame::Err,
        ("INFO", _) => {
            let json = line.trim_start()[verb.len()..].trim();
            ServerFrame::Info { tls_required: top_level_true(json, "tls_required") }
        }
        ("MSG" | "HMSG", _) => return parse_msg(buf, line_len, verb == "HMSG", &args),
        _ => return Err(ProxyError::Malformed("unknown NATS server verb")),
    };
    Ok(Some((frame, line_len)))
}

fn parse_pub(buf: &[u8], line_len: usize, headers: bool, args: &[&str]) -> Parsed<ClientFrame> {
    let (subject, reply_to, sizes) = match (headers, args) {
        (false, [subject, n]) => (subject, None, vec![*n]),
        (false, [subject, reply, n]) => (subject, Some(reply), vec![*n]),
        (true, [subject, hdr, total]) => (subject, None, vec![*hdr, *total]),
        (true, [subject, reply, hdr, total]) => (subject, Some(reply), vec![*hdr, *total]),
        _ => return Err(ProxyError::Malformed("bad PUB arguments")),
    };
    let Some((header_block, payload, used)) = take_body(buf, line_len, &sizes)? else {
        return Ok(None);
    };
    let publish = Publish {
        subject: (*subject).to_owned(),
        reply_to: reply_to.map(|reply| (*reply).to_owned()),
        header_block,
        payload,
    };
    Ok(Some((ClientFrame::Pub(publish), used)))
}

fn parse_msg(buf: &[u8], line_len: usize, headers: bool, args: &[&str]) -> Parsed<ServerFrame> {
    let (subject, sid, reply_to, sizes) = match (headers, args) {
        (false, [subject, sid, n]) => (subject, sid, None, vec![*n]),
        (false, [subject, sid, reply, n]) => (subject, sid, Some(reply), vec![*n]),
        (true, [subject, sid, hdr, total]) => (subject, sid, None, vec![*hdr, *total]),
        (true, [subject, sid, reply, hdr, total]) => {
            (subject, sid, Some(reply), vec![*hdr, *total])
        }
        _ => return Err(ProxyError::Malformed("bad MSG arguments")),
    };
    let Some((header_block, payload, used)) = take_body(buf, line_len, &sizes)? else {
        return Ok(None);
    };
    let delivery = Delivery {
        subject: (*subject).to_owned(),
        sid: (*sid).to_owned(),
        reply_to: reply_to.map(|reply| (*reply).to_owned()),
        header_block,
        payload,
    };
    Ok(Some((ServerFrame::Msg(delivery), used)))
}

/// The header block, the payload, and the length of the whole frame.
type Body3 = (Vec<u8>, Vec<u8>, usize);

/// Cuts the header block and payload after a line. `sizes` is `[payload]` or
/// `[header bytes, total bytes]`. Returns the block, the payload, and the frame length.
fn take_body(buf: &[u8], line_len: usize, sizes: &[&str]) -> Result<Option<Body3>, ProxyError> {
    let number = |text: &str| decimal(text).ok_or(ProxyError::Malformed("bad NATS byte count"));
    let (header_len, total) = match sizes {
        [n] => (0, number(n)?),
        [hdr, total] => (number(hdr)?, number(total)?),
        _ => return Err(ProxyError::Malformed("bad NATS byte count")),
    };
    check_size(total)?;
    if header_len > total {
        return Err(ProxyError::Malformed("header bytes over total bytes"));
    }
    let end = line_len + total;
    if buf.len() < end + CRLF.len() {
        return Ok(None);
    }
    if &buf[end..end + CRLF.len()] != CRLF {
        return Err(ProxyError::Malformed("payload not followed by CRLF"));
    }
    let block = &buf[line_len..line_len + header_len];
    if header_len > 0 && !(block.starts_with(HEADER_VERSION) && block.ends_with(b"\r\n\r\n")) {
        return Err(ProxyError::Malformed("bad header block"));
    }
    let payload = &buf[line_len + header_len..end];
    Ok(Some((block.to_vec(), payload.to_vec(), end + CRLF.len())))
}

/// The first line of `buf` without its CRLF, and the bytes it used with the CRLF.
fn split_line(buf: &[u8]) -> Result<Option<(&str, usize)>, ProxyError> {
    let window = &buf[..buf.len().min(MAX_LINE + CRLF.len())];
    let Some(end) = window.windows(CRLF.len()).position(|pair| pair == CRLF) else {
        // The CR of a line at the limit can come before its LF.
        return if buf.len() >= MAX_LINE + CRLF.len() {
            Err(ProxyError::Malformed("NATS line too long"))
        } else {
            Ok(None)
        };
    };
    let line = std::str::from_utf8(&buf[..end])
        .map_err(|_| ProxyError::Malformed("NATS line is not UTF-8"))?;
    Ok(Some((line, end + CRLF.len())))
}

/// True when the top level of the JSON object `json` has `key` set to `true`. The JSON is not
/// parsed in full: the proxy needs two flags, and a key inside a nested value must not count.
fn top_level_true(json: &str, key: &str) -> bool {
    let bytes = json.as_bytes();
    let (mut depth, mut i) = (0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                let start = i + 1;
                i = start;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                let name = bytes.get(start..i.min(bytes.len()));
                let rest = bytes.get(i + 1..).unwrap_or_default();
                let rest = rest.trim_ascii_start();
                if depth == 1 && name == Some(key.as_bytes()) && rest.starts_with(b":") {
                    return rest[1..].trim_ascii_start().starts_with(b"true");
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// True when `subject` matches `pattern`. `*` is one token and a final `>` is one or more.
#[must_use]
pub fn subject_matches(pattern: &str, subject: &str) -> bool {
    let mut subject_tokens = subject.split('.');
    for token in pattern.split('.') {
        match (token, subject_tokens.next()) {
            (">", Some(_)) => return true,
            ("*", Some(_)) => {}
            (token, Some(have)) if token == have => {}
            _ => return false,
        }
    }
    subject_tokens.next().is_none()
}

/// A `MSG` or, with a header block, `HMSG` frame.
#[must_use]
pub fn encode_delivery(
    subject: &str,
    sid: &str,
    reply_to: Option<&str>,
    header_block: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let reply = reply_to.map(|reply| format!("{reply} ")).unwrap_or_default();
    let line = if header_block.is_empty() {
        format!("MSG {subject} {sid} {reply}{}\r\n", payload.len())
    } else {
        let (header, total) = (header_block.len(), header_block.len() + payload.len());
        format!("HMSG {subject} {sid} {reply}{header} {total}\r\n")
    };
    [line.as_bytes(), header_block, payload, CRLF].concat()
}

/// The status 503 message that a server sends for a request that nobody serves.
#[must_use]
pub fn no_responders(reply_to: &str, sid: &str) -> Vec<u8> {
    encode_delivery(reply_to, sid, None, b"NATS/1.0 503\r\n\r\n", b"")
}
