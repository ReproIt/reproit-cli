use std::{
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    time::Duration,
};

use crate::{Error, ErrorCode, adapter::OperationDeadline};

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
    pub partial_bytes: Option<usize>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HttpResponse {
    pub body: Vec<u8>,
    pub status: u16,
}

pub fn send(request: &HttpRequest<'_>, max_response_bytes: usize) -> Result<HttpResponse, Error> {
    validate_request(request)?;
    let deadline = OperationDeadline::new(request.timeout)?;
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
    let mut stream = TcpStream::connect_timeout(&request.address, deadline.remaining()?)?;
    write_before_deadline(&mut stream, head.as_bytes(), deadline)?;
    if let Some(maximum_bytes) = request.partial_bytes {
        let written = request.body.len().min(maximum_bytes);
        write_before_deadline(&mut stream, &request.body[..written], deadline)?;
        if written < request.body.len() {
            stream.shutdown(Shutdown::Write)?;
        }
    } else {
        write_before_deadline(&mut stream, request.body, deadline)?;
    }
    stream.flush()?;

    let response_body_limit = request.partial_bytes.map_or(max_response_bytes, |maximum| {
        maximum.min(max_response_bytes)
    });
    // Chunk framing can exceed the decoded body size. Keep a separate wire bound.
    let maximum = response_body_limit
        .checked_mul(8)
        .and_then(|maximum| maximum.checked_add(2 * MAX_HEADER_BYTES))
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The HTTP response limit overflowed."))?;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8_192];
    loop {
        stream.set_read_timeout(Some(deadline.remaining()?))?;
        let count = match stream.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > maximum {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The HTTP response exceeds the wire limit.",
            ));
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            if split > MAX_HEADER_BYTES {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The HTTP response headers exceed the limit.",
                ));
            }
            if request.method == "HEAD" {
                break;
            }
        } else if bytes.len() > MAX_HEADER_BYTES {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The HTTP response headers exceed the limit.",
            ));
        }
    }
    parse_response(&bytes, request.method, response_body_limit)
}

fn write_before_deadline(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: OperationDeadline,
) -> Result<(), Error> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(deadline.remaining()?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(Error::adapter("The HTTP request could not be written.")),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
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
            partial_bytes: None,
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
        || !valid_header_value(request.host, 255)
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

fn parse_response(
    bytes: &[u8],
    method: &str,
    maximum_body_bytes: usize,
) -> Result<HttpResponse, Error> {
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
    if method == "HEAD" || status == 204 || status == 304 {
        return Ok(HttpResponse {
            body: Vec::new(),
            status,
        });
    }
    let encoded_body = &bytes[split + 4..];
    let transfer_encoding = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("transfer-encoding")
            .then_some(value.trim())
    });
    let content_length = head
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then_some(value.trim())
        })
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| Error::adapter("The HTTP response length is invalid."))
        })
        .transpose()?;
    let body = match transfer_encoding {
        Some(value) if value.eq_ignore_ascii_case("chunked") && content_length.is_none() => {
            decode_chunks(encoded_body, maximum_body_bytes)?
        }
        Some(_) => return Err(Error::adapter("The HTTP response framing is unsupported.")),
        None => encoded_body.to_vec(),
    };
    if content_length.is_some_and(|length| body.len() != length) {
        return Err(Error::adapter("The HTTP response body is incomplete."));
    }
    if body.len() > maximum_body_bytes {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The HTTP response body exceeds the limit.",
        ));
    }
    Ok(HttpResponse { body, status })
}

fn decode_chunks(mut bytes: &[u8], maximum: usize) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    loop {
        let end = bytes
            .windows(2)
            .position(|pair| pair == b"\r\n")
            .ok_or_else(|| Error::adapter("The HTTP chunk header is incomplete."))?;
        let line = std::str::from_utf8(&bytes[..end])
            .map_err(|_| Error::adapter("The HTTP chunk header is invalid."))?;
        let size = line.split(';').next().unwrap_or("");
        if size.is_empty() || !size.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::adapter("The HTTP chunk size is invalid."));
        }
        let size = usize::from_str_radix(size, 16)
            .map_err(|_| Error::adapter("The HTTP chunk size is invalid."))?;
        bytes = &bytes[end + 2..];
        if size == 0 {
            if bytes == b"\r\n" || (bytes.len() <= MAX_HEADER_BYTES && bytes.ends_with(b"\r\n\r\n"))
            {
                return Ok(body);
            }
            return Err(Error::adapter("The HTTP chunk trailer is incomplete."));
        }
        if size > maximum.saturating_sub(body.len()) {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The HTTP response body exceeds the limit.",
            ));
        }
        let end = size
            .checked_add(2)
            .ok_or_else(|| Error::adapter("The HTTP chunk size is invalid."))?;
        if bytes.get(size..end) != Some(b"\r\n") {
            return Err(Error::adapter("The HTTP chunk body is incomplete."));
        }
        body.extend_from_slice(&bytes[..size]);
        bytes = &bytes[end..];
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
