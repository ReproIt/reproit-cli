//! Sends the recorded inbound request to the app. This is a small HTTP/1.1 client on purpose:
//! it talks only to the app on loopback, sends `connection: close`, and needs only the status.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reproit_record::{HttpRequest, OpId};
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

/// The request bytes for `req`, tagged with the operation ID.
///
/// # Errors
/// The recorded body is not valid base64.
pub fn encode(req: &HttpRequest, op: &OpId, port: u16) -> Result<Vec<u8>> {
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
    let _ = write!(
        head,
        "x-reproit-op: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        op.as_str(),
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(&body);
    Ok(out)
}

/// The status code on the first line of an HTTP/1.x response.
///
/// # Errors
/// The response does not start with a status line.
pub fn parse_status(response: &[u8]) -> Result<u16> {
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

/// Sends the request and reads the reply until the app closes the connection.
///
/// # Errors
/// The connection fails, the timeout passes, or the reply has no status line.
pub async fn send(req: &HttpRequest, op: &OpId, port: u16, timeout: Duration) -> Result<u16> {
    let bytes = encode(req, op, port)?;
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
    parse_status(&response)
}
