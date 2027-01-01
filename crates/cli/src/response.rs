//! Follows the replayed response to its end. A connection that closes before the end is no
//! answer, so this finds the end of every response that a client can: with interim responses,
//! any number and form of headers, and a body of any size. It keeps only the status.

use anyhow::{Result, bail};

/// The longest part of a line that is kept. No status, length, or chunk size is longer.
const MAX_LINE: usize = 64 * 1024;

/// What the next bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// Status line of an interim or final response.
    Status,
    Header,
    /// The bytes left of a body or of a chunk.
    Body(u64),
    ChunkSize,
    /// The line end after the data of a chunk.
    ChunkEnd,
    Trailer,
    /// Only the close ends the body, or its framing is not valid HTTP.
    UntilClose,
    Ended,
}

pub(crate) struct Response {
    part: Part,
    line: Vec<u8>,
    head_only: bool,
    status: u16,
    length: Option<u64>,
    chunked: bool,
}

impl Response {
    /// The response to a request with `method`. A HEAD request gets no body.
    pub(crate) fn to(method: &str) -> Self {
        Self {
            part: Part::Status,
            line: Vec::new(),
            head_only: method.eq_ignore_ascii_case("HEAD"),
            status: 0,
            length: None,
            chunked: false,
        }
    }

    /// Takes the next bytes of the connection.
    ///
    /// # Errors
    /// The response does not start with a status line.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            match self.part {
                Part::UntilClose | Part::Ended => return Ok(()),
                Part::Body(left) => {
                    let used = usize::try_from(left).map_or(bytes.len(), |n| n.min(bytes.len()));
                    bytes = &bytes[used..];
                    self.part = match left - used as u64 {
                        0 if self.chunked => Part::ChunkEnd,
                        0 => Part::Ended,
                        left => Part::Body(left),
                    };
                }
                _ => {
                    let end = bytes.iter().position(|b| *b == b'\n');
                    let used = end.map_or(bytes.len(), |end| end + 1);
                    let room = MAX_LINE - self.line.len();
                    self.line.extend_from_slice(&bytes[..used.min(room)]);
                    bytes = &bytes[used..];
                    if end.is_some() {
                        let line = std::mem::take(&mut self.line);
                        self.part = self.after(line.trim_ascii_end())?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The part that comes after `line`, which is a whole line without its end.
    fn after(&mut self, line: &[u8]) -> Result<Part> {
        Ok(match self.part {
            Part::Status => {
                self.status = parse_status(line)?;
                (self.length, self.chunked) = (None, false);
                Part::Header
            }
            Part::Header if line.is_empty() => self.body(),
            Part::Header => {
                self.header(line);
                Part::Header
            }
            Part::ChunkSize => match chunk_size(line) {
                Some(0) => Part::Trailer,
                Some(size) => Part::Body(size),
                None => Part::UntilClose,
            },
            Part::ChunkEnd => Part::ChunkSize,
            Part::Trailer if line.is_empty() => Part::Ended,
            other => other,
        })
    }

    fn header(&mut self, line: &[u8]) {
        let Some(colon) = line.iter().position(|b| *b == b':') else { return };
        let (name, value) = (&line[..colon], String::from_utf8_lossy(&line[colon + 1..]));
        if name.eq_ignore_ascii_case(b"content-length") {
            // Of two lengths that differ, the longer one asks for more proof of the end.
            self.length = self.length.max(value.trim().parse().ok());
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            let last = value.rsplit(',').next().unwrap_or_default();
            self.chunked = last.trim().eq_ignore_ascii_case("chunked");
        }
    }

    /// What comes after the head.
    fn body(&self) -> Part {
        match (self.status, self.length) {
            // Interim: the answer is still to come. 101 is final, and the rest is not HTTP.
            (100 | 102..=199, _) => Part::Status,
            (204 | 304, _) => Part::Ended,
            _ if self.head_only => Part::Ended,
            _ if self.chunked => Part::ChunkSize,
            (_, Some(0)) => Part::Ended,
            (_, Some(length)) => Part::Body(length),
            (_, None) => Part::UntilClose,
        }
    }

    /// True when the whole answer came, so that the connection can take the next request.
    pub(crate) fn ended(&self) -> bool {
        self.part == Part::Ended
    }

    /// The status, now that the connection is closed or the answer has ended.
    ///
    /// # Errors
    /// There is no final status line, or the close came before the end of the response.
    pub(crate) fn closed(self) -> Result<u16> {
        match self.part {
            Part::Ended | Part::UntilClose => Ok(self.status),
            Part::Status => Err(no_status(&self.line)),
            _ => bail!(
                "the app closed the connection before the end of the response (status {})",
                self.status
            ),
        }
    }
}

fn no_status(line: &[u8]) -> anyhow::Error {
    let line = String::from_utf8_lossy(line);
    anyhow::anyhow!("the app sent no HTTP status line: {:?}", line.trim_end())
}

fn parse_status(line: &[u8]) -> Result<u16> {
    let text = String::from_utf8_lossy(line);
    let mut parts = text.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    let status = status.filter(|s| version.starts_with("HTTP/1.") && (100..=599).contains(s));
    status.ok_or_else(|| no_status(line))
}

fn chunk_size(line: &[u8]) -> Option<u64> {
    let size = line.split(|b| *b == b';').next()?;
    u64::from_str_radix(std::str::from_utf8(size).ok()?.trim(), 16).ok()
}
