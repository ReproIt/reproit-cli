//! HTTP/1.1 heads that `http_codec` refuses: a header value that is not UTF-8, more headers than
//! it takes, or a header name with a character that HTTP forbids. Servers accept many of them, so
//! record mode reads such a head only to find the route, the op tag, and the body, and sends its
//! own bytes on. Nothing here is recorded, because a value that is not UTF-8 would change.

use httparse::{EMPTY_HEADER, Header, ParserConfig, Status};

use crate::http_codec::{
    Framing, Headers, MAX_HEAD_BYTES, RequestHead, ResponseHead, clean_headers, header,
    parse_request_head, parse_response_head, write_framing, write_headers,
};
use crate::{Parsed, ProxyError};

/// A head, and whether `http_codec` refused it. The header values of a refused head are lossy.
pub(crate) type Lenient<T> = (T, bool);

/// `parse_request_head` that also takes a refused head. Its size bounds the header count: 64 KiB,
/// so at most 16,384 headers.
pub(crate) fn any_request_head(buf: &[u8]) -> Parsed<Lenient<RequestHead>> {
    match parse_request_head(buf) {
        Err(ProxyError::Malformed(_)) => {}
        strict => return Ok(strict?.map(|(head, used)| ((head, false), used))),
    }
    lenient(
        buf,
        |buf, slots| {
            let mut req = httparse::Request::new(slots);
            let mut config = ParserConfig::default();
            let config = config.ignore_invalid_headers_in_requests(true);
            let Status::Complete(used) = config.parse_request(&mut req, buf)? else {
                return Ok(None);
            };
            let head = RequestHead {
                method: req.method.unwrap_or_default().to_owned(),
                target: req.path.unwrap_or_default().to_owned(),
                version: req.version.unwrap_or(1),
                headers: lossy(req.headers),
            };
            Ok(Some((head, used)))
        },
        |head| &head.headers,
    )
}

/// `any_request_head` for a response.
pub(crate) fn any_response_head(buf: &[u8]) -> Parsed<Lenient<ResponseHead>> {
    match parse_response_head(buf) {
        Err(ProxyError::Malformed(_)) => {}
        strict => return Ok(strict?.map(|(head, used)| ((head, false), used))),
    }
    lenient(
        buf,
        |buf, slots| {
            let mut res = httparse::Response::new(slots);
            let mut config = ParserConfig::default();
            let config = config.ignore_invalid_headers_in_responses(true);
            let Status::Complete(used) = config.parse_response(&mut res, buf)? else {
                return Ok(None);
            };
            let head = ResponseHead {
                status: res.code.unwrap_or_default(),
                version: res.version.unwrap_or(1),
                headers: lossy(res.headers),
            };
            Ok(Some((head, used)))
        },
        |head| &head.headers,
    )
}

fn lenient<T>(
    buf: &[u8],
    parse: impl for<'b> FnOnce(
        &'b [u8],
        &mut [Header<'b>],
    ) -> Result<Option<(T, usize)>, httparse::Error>,
    headers: fn(&T) -> &Headers,
) -> Parsed<Lenient<T>> {
    let head = &buf[..buf.len().min(MAX_HEAD_BYTES)];
    let mut slots = vec![EMPTY_HEADER; head.split(|&b| b == b'\n').count()];
    let bad = ProxyError::Malformed("http head");
    match parse(head, &mut slots) {
        Err(_) => Err(bad),
        Ok(None) if buf.len() > MAX_HEAD_BYTES => Err(ProxyError::TooLarge { size: buf.len() }),
        Ok(None) => Ok(None),
        // A header that the parser skipped must not frame the body for the next server.
        Ok(Some((parsed, used))) if hides_framing(&buf[..used], headers(&parsed)) => Err(bad),
        Ok(Some((parsed, used))) => Ok(Some(((parsed, true), used))),
    }
}

fn lossy(raw: &[Header<'_>]) -> Headers {
    raw.iter().map(|h| (h.name.to_owned(), String::from_utf8_lossy(h.value).into_owned())).collect()
}

/// The header name of a line, in lower case. A line without a colon has an empty name.
fn name_of(line: &[u8]) -> String {
    let end = line.iter().position(|&b| b == b':').unwrap_or(0);
    String::from_utf8_lossy(&line[..end]).trim().to_ascii_lowercase()
}

fn hides_framing(raw: &[u8], parsed: &Headers) -> bool {
    ["transfer-encoding", "content-length"].iter().any(|framing| {
        let lines = raw.split(|&b| b == b'\n').filter(|line| name_of(line) == *framing);
        lines.count() != parsed.iter().filter(|(n, _)| n.eq_ignore_ascii_case(framing)).count()
    })
}

/// The header lines of `raw_head` that `keep` accepts by lower-case name. A continuation line goes
/// with the header before it.
fn lines(raw_head: &[u8], keep: impl Fn(&str) -> bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut kept = false;
    for line in raw_head.split_inclusive(|&b| b == b'\n').skip(1) {
        if line.trim_ascii().is_empty() {
            break;
        }
        if !line.starts_with(b" ") && !line.starts_with(b"\t") {
            kept = keep(&name_of(line));
        }
        if kept {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Headers to send on: the parsed ones, or the lines of a refused head.
pub(crate) enum Fields<'a> {
    Parsed(&'a [(String, String)]),
    Raw {
        head: &'a [u8],
        /// The headers of `head` as parsed, which name those for this hop only.
        parsed: &'a [(String, String)],
        /// Adds `connection: close`, for a request.
        close: bool,
    },
}

impl Fields<'_> {
    pub(crate) fn write(&self, out: &mut Vec<u8>, framing: Framing) {
        let (head, parsed, close) = match self {
            Self::Parsed(headers) => return write_headers(out, headers, framing),
            Self::Raw { head, parsed, close } => (head, parsed, *close),
        };
        let kept = clean_headers(parsed).1;
        out.extend(lines(head, |name| {
            let for_this_hop = header(parsed, name).is_some() && header(&kept, name).is_none();
            !for_this_hop && (framing == Framing::AsIs || name != "content-length")
        }));
        if close {
            out.extend_from_slice(b"connection: close\r\n");
        }
        write_framing(out, framing);
    }
}

/// `raw_head` without the headers meant for the proxy (`Proxy-Authorization`,
/// `Proxy-Connection`, `x-reproit-op`), for a request that goes on raw. The framing headers stay,
/// so the body after the head still matches it.
pub(crate) fn without_proxy_headers(raw_head: &[u8]) -> Vec<u8> {
    let start = raw_head.iter().position(|&b| b == b'\n').map_or(raw_head.len(), |at| at + 1);
    let kept = lines(raw_head, |name| !name.starts_with("proxy-") && name != "x-reproit-op");
    let blank: &[u8] = if raw_head.ends_with(b"\r\n") { b"\r\n" } else { b"\n" };
    [&raw_head[..start], &kept, blank].concat()
}
