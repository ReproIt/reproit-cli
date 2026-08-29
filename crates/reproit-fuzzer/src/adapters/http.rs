use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use crate::{Error, ErrorCode};

pub const FUZZ_CONTEXT_HEADER: &str = "ReproIt-Fuzz-Context";
pub const PARENT_OPERATION_HEADER: &str = "ReproIt-Parent-Operation";
const MAX_HEADER_BYTES: usize = 16_384;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HttpRequest<'a> {
    pub address: SocketAddr,
    pub body: &'a [u8],
    pub context: Option<&'a str>,
    pub host: &'a str,
    pub method: &'a str,
    pub parent_operation: Option<&'a str>,
    pub path: &'a str,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HttpResponse {
    pub body: Vec<u8>,
    pub status: u16,
}

pub fn send(request: &HttpRequest<'_>, max_response_bytes: usize) -> Result<HttpResponse, Error> {
    validate_request(request)?;
    let mut stream = TcpStream::connect_timeout(&request.address, request.timeout)?;
    stream.set_read_timeout(Some(request.timeout))?;
    stream.set_write_timeout(Some(request.timeout))?;
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        request.method,
        request.path,
        request.host,
        request.body.len()
    );
    if let Some(context) = request.context {
        head.push_str(FUZZ_CONTEXT_HEADER);
        head.push_str(": ");
        head.push_str(context);
        head.push_str("\r\n");
    }
    if let Some(parent) = request.parent_operation {
        head.push_str(PARENT_OPERATION_HEADER);
        head.push_str(": ");
        head.push_str(parent);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    if head.len() > MAX_HEADER_BYTES {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The HTTP request headers exceed the limit.",
        ));
    }
    stream.write_all(head.as_bytes())?;
    stream.write_all(request.body)?;
    stream.flush()?;

    let maximum = max_response_bytes
        .checked_add(MAX_HEADER_BYTES)
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The HTTP response limit overflowed."))?;
    let mut bytes = Vec::new();
    stream
        .take(u64::try_from(maximum + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The HTTP response exceeds the output limit.",
        ));
    }
    parse_response(&bytes, max_response_bytes)
}

pub fn is_ready(
    address: SocketAddr,
    host: &str,
    timeout: Duration,
    max_response_bytes: usize,
) -> bool {
    send(
        &HttpRequest {
            address,
            body: &[],
            context: None,
            host,
            method: "HEAD",
            parent_operation: None,
            path: "/",
            timeout,
        },
        max_response_bytes,
    )
    .is_ok()
}

fn validate_request(request: &HttpRequest<'_>) -> Result<(), Error> {
    if !request.address.ip().is_loopback()
        || !matches!(
            request.method,
            "DELETE" | "GET" | "HEAD" | "PATCH" | "POST" | "PUT"
        )
        || !request.path.starts_with('/')
        || request.path.len() > 2_048
        || request.path.bytes().any(|byte| !byte.is_ascii_graphic())
        || request.host.is_empty()
        || request.host.len() > 255
        || request
            .context
            .is_some_and(|value| !valid_header_value(value, 4_096))
        || request
            .parent_operation
            .is_some_and(|value| !valid_header_value(value, 128))
    {
        return Err(Error::adapter("The HTTP request is invalid."));
    }
    Ok(())
}

fn valid_header_value(value: &str, maximum: usize) -> bool {
    !value.is_empty() && value.len() <= maximum && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn parse_response(bytes: &[u8], maximum_body_bytes: usize) -> Result<HttpResponse, Error> {
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| Error::adapter("The HTTP response headers are incomplete."))?;
    if split > MAX_HEADER_BYTES {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The HTTP response headers exceed the limit.",
        ));
    }
    let head = std::str::from_utf8(&bytes[..split])
        .map_err(|_| Error::adapter("The HTTP response headers are invalid."))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status))
        .ok_or_else(|| Error::adapter("The HTTP response status is invalid."))?;
    let body = bytes[split + 4..].to_vec();
    if body.len() > maximum_body_bytes {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The HTTP response body exceeds the limit.",
        ));
    }
    Ok(HttpResponse { body, status })
}
