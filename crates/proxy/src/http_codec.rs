//! HTTP/1.1 heads (through `httparse`), body framing, header cleanup, and encoding. The proxy
//! decodes every body and sends it on with a Content-Length, so a recorded body is the real
//! payload and not chunk framing.

use reproit_record::OpId;

use crate::http_raw::Fields;
use crate::{ProxyError, check_size, decimal};

const MAX_HEADERS: usize = 128;
pub(crate) const MAX_HEAD_BYTES: usize = 64 * 1024;
const OP_HEADER: &str = "x-reproit-op";
/// Headers for one hop only. The proxy frames each hop itself. `expect` is here because the
/// proxy answers `100-continue` itself.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
];

pub type Headers = Vec<(String, String)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    pub target: String,
    /// The minor version: 0 for HTTP/1.0, 1 for HTTP/1.1.
    pub version: u8,
    pub headers: Headers,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub version: u8,
    pub headers: Headers,
}

/// How a body is framed on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    Empty,
    Length(usize),
    Chunked,
    UntilClose,
}

/// Parses a request head at the start of `buf`.
///
/// # Errors
/// The head is not valid HTTP/1.x, has a header that is not UTF-8, or is over 64 KiB.
pub fn parse_request_head(buf: &[u8]) -> Result<Option<(RequestHead, usize)>, ProxyError> {
    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut slots);
    let used = match req.parse(buf) {
        Ok(httparse::Status::Complete(used)) => head_size(used)?,
        Ok(httparse::Status::Partial) => return partial(buf),
        Err(_) => return Err(ProxyError::Malformed("http request head")),
    };
    let head = RequestHead {
        method: req.method.unwrap_or_default().to_owned(),
        target: req.path.unwrap_or_default().to_owned(),
        version: req.version.unwrap_or(1),
        headers: to_headers(req.headers)?,
    };
    Ok(Some((head, used)))
}

/// Parses a response head at the start of `buf`.
///
/// # Errors
/// The head is not valid HTTP/1.x, has a header that is not UTF-8, or is over 64 KiB.
pub fn parse_response_head(buf: &[u8]) -> Result<Option<(ResponseHead, usize)>, ProxyError> {
    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut res = httparse::Response::new(&mut slots);
    let used = match res.parse(buf) {
        Ok(httparse::Status::Complete(used)) => head_size(used)?,
        Ok(httparse::Status::Partial) => return partial(buf),
        Err(_) => return Err(ProxyError::Malformed("http response head")),
    };
    let head = ResponseHead {
        status: res.code.unwrap_or_default(),
        version: res.version.unwrap_or(1),
        headers: to_headers(res.headers)?,
    };
    Ok(Some((head, used)))
}

fn partial<T>(buf: &[u8]) -> Result<Option<T>, ProxyError> {
    head_size(buf.len()).map(|_| None)
}

/// A head that came in one read has the same limit as one that came in parts.
fn head_size(size: usize) -> Result<usize, ProxyError> {
    if size > MAX_HEAD_BYTES { Err(ProxyError::TooLarge { size }) } else { Ok(size) }
}

fn to_headers(raw: &[httparse::Header<'_>]) -> Result<Headers, ProxyError> {
    raw.iter()
        .map(|h| {
            let value = std::str::from_utf8(h.value)
                .map_err(|_| ProxyError::Malformed("header value is not UTF-8"))?;
            Ok((h.name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// The value of the first header called `name`, any case.
#[must_use]
pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// True when a comma-separated header holds `token`, any case.
#[must_use]
pub fn header_has(headers: &[(String, String)], name: &str, token: &str) -> bool {
    headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .flat_map(|(_, v)| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case(token))
}

/// The framing of a request body.
///
/// # Errors
/// An unknown transfer coding, a Content-Length that is not a number or differs between
/// copies, or a length over the frame limit.
pub fn request_body_kind(headers: &[(String, String)]) -> Result<BodyKind, ProxyError> {
    Ok(declared_kind(headers)?.unwrap_or(BodyKind::Empty))
}

/// The framing of a response body, which depends on the request method and the status.
///
/// # Errors
/// As for `request_body_kind`.
pub fn response_body_kind(
    method: &str,
    status: u16,
    headers: &[(String, String)],
) -> Result<BodyKind, ProxyError> {
    if is_bodiless(method, status) {
        return Ok(BodyKind::Empty);
    }
    Ok(declared_kind(headers)?.unwrap_or(BodyKind::UntilClose))
}

/// HEAD responses, 1xx, 204, and 304 never have a body.
#[must_use]
pub fn is_bodiless(method: &str, status: u16) -> bool {
    method.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&status)
        || matches!(status, 204 | 304)
}

fn declared_kind(headers: &[(String, String)]) -> Result<Option<BodyKind>, ProxyError> {
    let mut codings = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("transfer-encoding"));
    if let Some((_, coding)) = codings.next() {
        // A second header adds a coding to the first one.
        let only_chunked =
            coding.trim().eq_ignore_ascii_case("chunked") && codings.next().is_none();
        return if only_chunked {
            Ok(Some(BodyKind::Chunked))
        } else {
            Err(ProxyError::Unsupported("transfer coding"))
        };
    }
    let mut length = None;
    for (_, value) in headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-length")) {
        let parsed = decimal(value.trim()).ok_or(ProxyError::Malformed("content-length"))?;
        if length.is_some_and(|known| known != parsed) {
            return Err(ProxyError::Malformed("content-length copies differ"));
        }
        length = Some(parsed);
    }
    if let Some(len) = length {
        check_size(len)?;
    }
    Ok(length.map(BodyKind::Length))
}

/// Decodes a complete chunked body at the start of `buf`: the body and the bytes it used,
/// trailers included. Trailers are dropped.
///
/// # Errors
/// A chunk size is not hex, a chunk end is missing, or the body is over the frame limit.
pub fn decode_chunked(buf: &[u8]) -> Result<Option<(Vec<u8>, usize)>, ProxyError> {
    let (mut follow, mut body) = (BodyFollow::new(BodyKind::Chunked), Vec::new());
    let used = follow.feed(buf, &mut body)?;
    check_size(body.len())?;
    Ok(follow.ended().then_some((body, used)))
}

/// Follows a body as its bytes arrive, so that the proxy can pass on each read at once and still
/// find where the body ends. It decodes chunk framing on the way.
pub(crate) struct BodyFollow {
    state: Follow,
    /// A line of chunk framing that is not complete yet.
    line: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Follow {
    /// Payload bytes left of a Content-Length body.
    Length(usize),
    /// Payload bytes left of the current chunk.
    Data(usize),
    /// The CRLF after chunk data.
    DataEnd,
    Size,
    Trailer,
    UntilClose,
    Ended,
}

impl BodyFollow {
    pub(crate) fn new(kind: BodyKind) -> Self {
        let state = match kind {
            BodyKind::Empty | BodyKind::Length(0) => Follow::Ended,
            BodyKind::Length(len) => Follow::Length(len),
            BodyKind::Chunked => Follow::Size,
            BodyKind::UntilClose => Follow::UntilClose,
        };
        Self { state, line: Vec::new() }
    }

    /// True when the body is complete.
    pub(crate) fn ended(&self) -> bool {
        matches!(self.state, Follow::Ended)
    }

    /// True when the end of the stream now is the end of the body, not a cut.
    pub(crate) fn ends_at_close(&self) -> bool {
        matches!(self.state, Follow::UntilClose | Follow::Ended)
    }

    /// Appends the payload in `bytes` to `out`. Returns how many bytes belong to the body, which
    /// is fewer than all only when the body ended.
    pub(crate) fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<usize, ProxyError> {
        let mut rest = bytes;
        while let Some(&first) = rest.first() {
            let payload = match self.state {
                Follow::Ended => break,
                Follow::DataEnd | Follow::Size | Follow::Trailer => {
                    self.framing_byte(first)?;
                    rest = &rest[1..];
                    continue;
                }
                Follow::UntilClose => rest.len(),
                Follow::Length(left) | Follow::Data(left) => {
                    let used = left.min(rest.len());
                    self.state = match self.state {
                        Follow::Length(_) if left == used => Follow::Ended,
                        Follow::Length(_) => Follow::Length(left - used),
                        _ if left == used => Follow::DataEnd,
                        _ => Follow::Data(left - used),
                    };
                    used
                }
            };
            out.extend_from_slice(&rest[..payload]);
            rest = &rest[payload..];
        }
        Ok(bytes.len() - rest.len())
    }

    /// Takes one byte of chunk framing: the CRLF after data, or a size or trailer line.
    fn framing_byte(&mut self, byte: u8) -> Result<(), ProxyError> {
        self.line.push(byte);
        if matches!(self.state, Follow::DataEnd) && !b"\r\n".starts_with(&self.line) {
            return Err(ProxyError::Malformed("chunk end"));
        }
        if self.line.len() > MAX_HEAD_BYTES {
            return Err(ProxyError::Malformed("chunk line"));
        }
        let Some(line) = self.line.strip_suffix(b"\r\n") else { return Ok(()) };
        self.state = match self.state {
            Follow::DataEnd => Follow::Size,
            Follow::Trailer if line.is_empty() => Follow::Ended,
            Follow::Trailer => Follow::Trailer,
            _ => match chunk_size(line)? {
                0 => Follow::Trailer,
                size => Follow::Data(size),
            },
        };
        self.line.clear();
        Ok(())
    }
}

fn chunk_size(line: &[u8]) -> Result<usize, ProxyError> {
    let size_text = line.split(|&b| b == b';').next().unwrap_or_default();
    std::str::from_utf8(size_text)
        .ok()
        .map(str::trim)
        // `from_str_radix` also takes a `+`.
        .filter(|text| text.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|text| usize::from_str_radix(text, 16).ok())
        .ok_or(ProxyError::Malformed("chunk size"))
}

/// Removes `x-reproit-op` (returning its op ID when valid), hop-by-hop headers, and headers
/// that `Connection` names.
#[must_use]
pub fn clean_headers(headers: &[(String, String)]) -> (Option<OpId>, Headers) {
    let tag = header(headers, OP_HEADER).and_then(|v| OpId::try_from(v.trim().to_owned()).ok());
    let named: Vec<String> = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, v)| v.split(',').map(|t| t.trim().to_ascii_lowercase()))
        .collect();
    let kept = headers
        .iter()
        .filter(|(n, _)| {
            let lower = n.to_ascii_lowercase();
            lower != OP_HEADER && !HOP_BY_HOP.contains(&lower.as_str()) && !named.contains(&lower)
        })
        .cloned()
        .collect();
    (tag, kept)
}

/// Encodes a request with a Content-Length body. Methods that carry a body get the header even
/// when the body is empty.
#[must_use]
pub fn encode_request(
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    encode_request_fields(method, target, &Fields::Parsed(headers), body)
}

pub(crate) fn encode_request_fields(
    method: &str,
    target: &str,
    fields: &Fields<'_>,
    body: &[u8],
) -> Vec<u8> {
    let mut out = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
    let with_length = !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH");
    let framing = if with_length { Framing::Length(body.len()) } else { Framing::AsIs };
    fields.write(&mut out, framing);
    out.extend_from_slice(body);
    out
}

/// How the proxy frames a body it sends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// The headers stay as they are: no body, or a bodiless response.
    AsIs,
    Length(usize),
    Chunked,
    /// The body ends when the connection closes, for an HTTP/1.0 client.
    Close,
}

/// Encodes a response head for a body that follows with `framing`.
pub(crate) fn encode_head(status: u16, fields: &Fields<'_>, framing: Framing) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status)).into_bytes();
    fields.write(&mut out, framing);
    out
}

/// Appends one piece of a streamed body to `out`, as a chunk when the body is chunked.
pub(crate) fn encode_piece(framing: Framing, piece: &[u8], out: &mut Vec<u8>) {
    if piece.is_empty() {
        return;
    }
    if framing == Framing::Chunked {
        out.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
        out.extend_from_slice(piece);
        out.extend_from_slice(b"\r\n");
    } else {
        out.extend_from_slice(piece);
    }
}

/// Encodes a response. A bodiless response keeps its headers as they are (a HEAD response's
/// Content-Length describes the GET body). Any other gets a Content-Length for `body`.
#[must_use]
pub fn encode_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    bodiless: bool,
) -> Vec<u8> {
    if bodiless {
        return encode_head(status, &Fields::Parsed(headers), Framing::AsIs);
    }
    let mut out = encode_head(status, &Fields::Parsed(headers), Framing::Length(body.len()));
    out.extend_from_slice(body);
    out
}

pub(crate) fn write_headers(out: &mut Vec<u8>, headers: &[(String, String)], framing: Framing) {
    for (name, value) in headers {
        if framing != Framing::AsIs && name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    write_framing(out, framing);
}

/// Writes the header that frames the body, and the end of the head.
pub(crate) fn write_framing(out: &mut Vec<u8>, framing: Framing) {
    match framing {
        Framing::AsIs => {}
        Framing::Length(len) => {
            out.extend_from_slice(format!("content-length: {len}\r\n").as_bytes());
        }
        Framing::Chunked => out.extend_from_slice(b"transfer-encoding: chunked\r\n"),
        Framing::Close => out.extend_from_slice(b"connection: close\r\n"),
    }
    out.extend_from_slice(b"\r\n");
}

/// A reason phrase. Clients ignore it, and an empty one is valid HTTP/1.1.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        599 => "Reproit Diverged",
        _ => "",
    }
}
