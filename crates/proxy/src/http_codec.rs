//! HTTP/1.1 heads (through `httparse`), body framing, header cleanup, and encoding. The proxy
//! decodes every body and sends it on with a Content-Length, so a recorded body is the real
//! payload and not chunk framing.

use reproit_record::OpId;

use crate::{ProxyError, check_size};

const MAX_HEADERS: usize = 128;
const MAX_HEAD_BYTES: usize = 64 * 1024;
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
        Ok(httparse::Status::Complete(used)) => used,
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
        Ok(httparse::Status::Complete(used)) => used,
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
    if buf.len() > MAX_HEAD_BYTES {
        Err(ProxyError::TooLarge { size: buf.len() })
    } else {
        Ok(None)
    }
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
    if let Some(coding) = header(headers, "transfer-encoding") {
        return if coding.trim().eq_ignore_ascii_case("chunked") {
            Ok(Some(BodyKind::Chunked))
        } else {
            Err(ProxyError::Unsupported("transfer coding"))
        };
    }
    let mut length = None;
    for (_, value) in headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-length")) {
        let parsed: usize =
            value.trim().parse().map_err(|_| ProxyError::Malformed("content-length"))?;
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
    let mut body = Vec::new();
    let mut pos = 0;
    loop {
        let Some((line, next)) = line_at(buf, pos)? else {
            return Ok(None);
        };
        let size_text = line.split(|&b| b == b';').next().unwrap_or_default();
        let size = std::str::from_utf8(size_text)
            .ok()
            .and_then(|text| usize::from_str_radix(text.trim(), 16).ok())
            .ok_or(ProxyError::Malformed("chunk size"))?;
        check_size(body.len().saturating_add(size))?;
        pos = next;
        if size == 0 {
            return trailers(buf, pos).map(|end| end.map(|end| (body, end)));
        }
        if buf.len() < pos + size + 2 {
            return Ok(None);
        }
        if &buf[pos + size..pos + size + 2] != b"\r\n" {
            return Err(ProxyError::Malformed("chunk end"));
        }
        body.extend_from_slice(&buf[pos..pos + size]);
        pos += size + 2;
    }
}

/// Skips trailer lines up to the empty line. Returns the position after it.
fn trailers(buf: &[u8], mut pos: usize) -> Result<Option<usize>, ProxyError> {
    loop {
        let Some((line, next)) = line_at(buf, pos)? else {
            return Ok(None);
        };
        pos = next;
        if line.is_empty() {
            return Ok(Some(pos));
        }
    }
}

fn line_at(buf: &[u8], pos: usize) -> Result<Option<(&[u8], usize)>, ProxyError> {
    let rest = &buf[pos.min(buf.len())..];
    match rest.windows(2).position(|w| w == b"\r\n") {
        Some(end) => Ok(Some((&rest[..end], pos + end + 2))),
        None if rest.len() > MAX_HEAD_BYTES => Err(ProxyError::Malformed("chunk line")),
        None => Ok(None),
    }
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
    let mut out = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
    let with_length = !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH");
    write_headers(&mut out, headers, with_length.then_some(body.len()));
    out.extend_from_slice(body);
    out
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
    let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status)).into_bytes();
    if bodiless {
        write_headers(&mut out, headers, None);
    } else {
        write_headers(&mut out, headers, Some(body.len()));
        out.extend_from_slice(body);
    }
    out
}

fn write_headers(out: &mut Vec<u8>, headers: &[(String, String)], length: Option<usize>) {
    for (name, value) in headers {
        if length.is_some() && name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if let Some(len) = length {
        out.extend_from_slice(format!("content-length: {len}\r\n").as_bytes());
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
