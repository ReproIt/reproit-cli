//! TLS to a SQL Server that needs it. In TDS 7.4 the TLS handshake travels inside PRELOGIN
//! packets, and after it the TLS records go on the socket as they are. `TdsTls` wraps and
//! unwraps the handshake bytes, and `wrap_off` ends the wrapping when the handshake is done.

use std::io::{Error, ErrorKind};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::mssql_codec::{HEADER_LEN, PRELOGIN, RESPONSE};

/// TLS records are at most 16 KiB. A packet carries less, so that it stays under every
/// packet size a server accepts.
const CHUNK: usize = 4096 - HEADER_LEN;
const MAX_PLAIN: usize = 64 * 1024;

pub(crate) struct TdsTls<S> {
    inner: S,
    wrapped: bool,
    head: [u8; HEADER_LEN],
    head_len: usize,
    left: usize,
    /// Handshake bytes that wait to go out in one packet, as the server expects a flight.
    plain: Vec<u8>,
    out: Vec<u8>,
    out_pos: usize,
    packet_id: u8,
}

impl<S> TdsTls<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            wrapped: true,
            head: [0; HEADER_LEN],
            head_len: 0,
            left: 0,
            plain: Vec::new(),
            out: Vec::new(),
            out_pos: 0,
            packet_id: 1,
        }
    }

    /// Ends the wrapping. Call it after the handshake and a flush, so no packet is half sent.
    pub(crate) fn wrap_off(&mut self) {
        self.wrapped = false;
    }
}

impl<S: AsyncWrite + Unpin> TdsTls<S> {
    /// Wraps the waiting handshake bytes into packets and sends them.
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.out_pos >= self.out.len() && !self.plain.is_empty() {
            self.out.clear();
            self.out_pos = 0;
            let plain = std::mem::take(&mut self.plain);
            let mut chunks = plain.chunks(CHUNK).peekable();
            while let Some(chunk) = chunks.next() {
                let len = u16::try_from(HEADER_LEN + chunk.len()).unwrap_or(u16::MAX);
                let status = u8::from(chunks.peek().is_none());
                self.out.extend([PRELOGIN, status]);
                self.out.extend(len.to_be_bytes());
                self.out.extend([0, 0, self.packet_id, 0]);
                self.out.extend_from_slice(chunk);
                self.packet_id = self.packet_id.wrapping_add(1);
            }
        }
        while self.out_pos < self.out.len() {
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.out[self.out_pos..]))?;
            if n == 0 {
                return Poll::Ready(Err(ErrorKind::WriteZero.into()));
            }
            self.out_pos += n;
        }
        self.out.clear();
        self.out_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TdsTls<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if !this.wrapped {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        // The server answers a whole flight, so send what waits before waiting for it.
        ready!(this.drain(cx))?;
        while this.left == 0 {
            while this.head_len < HEADER_LEN {
                let mut head = ReadBuf::new(&mut this.head[this.head_len..]);
                ready!(Pin::new(&mut this.inner).poll_read(cx, &mut head))?;
                match head.filled().len() {
                    0 if this.head_len == 0 => return Poll::Ready(Ok(())),
                    0 => return Poll::Ready(Err(ErrorKind::UnexpectedEof.into())),
                    n => this.head_len += n,
                }
            }
            this.head_len = 0;
            let len = usize::from(u16::from_be_bytes([this.head[2], this.head[3]]));
            if len < HEADER_LEN || ![PRELOGIN, RESPONSE].contains(&this.head[0]) {
                return Poll::Ready(Err(Error::new(
                    ErrorKind::InvalidData,
                    "bad TLS wrapper packet",
                )));
            }
            this.left = len - HEADER_LEN;
        }
        let want = this.left.min(buf.remaining());
        let mut part = ReadBuf::new(buf.initialize_unfilled_to(want));
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut part))?;
        let n = part.filled().len();
        if n == 0 {
            return Poll::Ready(Err(ErrorKind::UnexpectedEof.into()));
        }
        buf.advance(n);
        this.left -= n;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TdsTls<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if !this.wrapped {
            return Pin::new(&mut this.inner).poll_write(cx, data);
        }
        // Bounded: a handshake flight is a few KiB, so a larger write waits for the drain.
        if this.plain.len() >= MAX_PLAIN {
            ready!(this.drain(cx))?;
        }
        let n = data.len().min(MAX_PLAIN);
        this.plain.extend_from_slice(&data[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}
