//! Sends the recorded inbound request to the app. This is a small HTTP/1.1 client on purpose:
//! it talks only to the app on loopback, sends `connection: close`, and needs only the status.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reproit_proxy::{BodyKind, decode_chunked, parse_response_head, response_body_kind};
use reproit_record::{Capture, HttpRequest, OpId, Origin};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Headers that belong to one connection, or that this client sets itself.
const SKIP: [&str; 11] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "x-reproit-op",
];

/// The longest response this client keeps. Replay needs only the status line.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

/// How the request tells the app where its body ends. An app can read these headers, so replay
/// sends the form that the app saw. Else code that fails without a length gets one and passes.
enum Framing {
    /// Neither header: the request has no body.
    Bare,
    Length,
    /// The `transfer-encoding` value. Its last coding is `chunked`.
    Chunked(String),
}

impl Framing {
    fn of(req: &HttpRequest, origin: Origin) -> Self {
        let values = |name: &str| {
            let named = req.headers.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name));
            named.map(|(_, v)| v.trim()).collect::<Vec<_>>().join(", ")
        };
        let coding = values("transfer-encoding");
        let last = coding.rsplit(',').next().unwrap_or_default().trim();
        if last.eq_ignore_ascii_case("chunked") && !coding.contains(['\r', '\n']) {
            Self::Chunked(coding)
        } else if !values("content-length").is_empty() || !origin.is_recorded() {
            // A spec says nothing about framing, and most clients send a length.
            Self::Length
        } else if req.body.is_empty() {
            Self::Bare
        } else {
            // HTTP/2 needs no length. Chunked also gives the app a body of unknown length.
            Self::Chunked("chunked".to_owned())
        }
    }
}

/// The request bytes for `req`, tagged with the operation ID.
///
/// # Errors
/// The recorded body is not valid base64.
pub fn encode(req: &HttpRequest, origin: Origin, op: &OpId, port: u16) -> Result<Vec<u8>> {
    let body = req.body.to_bytes()?;
    // A line break in a recorded header would split it into a forged header line.
    let unsafe_text = |t: &str| t.contains(['\r', '\n']);
    // The app may read the host (virtual hosts, custom domains), so replay sends the recorded one.
    let fallback = format!("127.0.0.1:{port}");
    let host = req
        .headers
        .iter()
        .find(|(n, v)| n.eq_ignore_ascii_case("host") && !v.is_empty() && !unsafe_text(v))
        .map_or(fallback.as_str(), |(_, v)| v.as_str());
    let mut head = format!("{} {} HTTP/1.1\r\nhost: {host}\r\n", req.method, req.target);
    for (name, value) in &req.headers {
        if !SKIP.contains(&name.to_ascii_lowercase().as_str())
            && !unsafe_text(name)
            && !unsafe_text(value)
        {
            let _ = write!(head, "{name}: {value}\r\n");
        }
    }
    let framing = Framing::of(req, origin);
    let _ = match &framing {
        Framing::Bare => Ok(()),
        // The real length: redaction can change the length of the recorded body.
        Framing::Length => write!(head, "content-length: {}\r\n", body.len()),
        Framing::Chunked(coding) => write!(head, "transfer-encoding: {coding}\r\n"),
    };
    let _ = write!(head, "x-reproit-op: {}\r\nconnection: close\r\n\r\n", op.as_str());
    let mut out = head.into_bytes();
    if !matches!(framing, Framing::Chunked(_)) {
        out.extend_from_slice(&body);
        return Ok(out);
    }
    if !body.is_empty() {
        out.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    Ok(out)
}

/// The status code on the first line of an HTTP/1.x response.
///
/// # Errors
/// The response does not start with a status line.
fn parse_status(response: &[u8]) -> Result<u16> {
    let line_end = response.iter().position(|b| *b == b'\n').unwrap_or(response.len());
    let line = String::from_utf8_lossy(&response[..line_end]);
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    match status {
        Some(status) if version.starts_with("HTTP/1.") && (100..=599).contains(&status) => {
            Ok(status)
        }
        _ => bail!("the app sent no HTTP status line: {:?}", line.trim_end()),
    }
}

/// True when the connection closed before the end of the response. A response that this client
/// cannot follow, such as one over the frame limit, counts as whole.
fn is_cut(method: &str, response: &[u8]) -> bool {
    let (head, used) = match parse_response_head(response) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let body = &response[used..];
    match response_body_kind(method, head.status, &head.headers) {
        Ok(BodyKind::Length(len)) => body.len() < len,
        Ok(BodyKind::Chunked) => matches!(decode_chunked(body), Ok(None)),
        Ok(BodyKind::Empty | BodyKind::UntilClose) | Err(_) => false,
    }
}

/// Sends the request and reads the reply until the app closes the connection.
///
/// # Errors
/// The connection fails, the timeout passes, or the reply has no status line or is cut short.
pub async fn send(capture: &Capture, port: u16, timeout: Duration) -> Result<u16> {
    let bytes = encode(&capture.request, capture.origin, &capture.op_id, port)?;
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(&bytes).await?;
        let mut response = Vec::new();
        stream.take(MAX_RESPONSE_BYTES).read_to_end(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    };
    let response = tokio::time::timeout(timeout, exchange)
        .await
        .with_context(|| format!("the app did not answer within {} ms", timeout.as_millis()))?
        .context("the replayed request failed")?;
    let status = parse_status(&response)?;
    if is_cut(&capture.request.method, &response) {
        bail!("the app closed the connection before the end of the response (status {status})");
    }
    Ok(status)
}
