//! The connection to an app that serves many captures. It stays open between two requests, so
//! that ten thousand replays do not use ten thousand ports.

use std::time::Duration;

use anyhow::{Context, Result};
use reproit_record::Capture;
use socket2::SockRef;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::request::{self, FAILED, READ_BYTES};
use crate::response::Response;

pub(super) struct Connection {
    port: u16,
    stream: Option<TcpStream>,
    buf: Vec<u8>,
}

impl Connection {
    pub(super) fn to(port: u16) -> Self {
        Self { port, stream: None, buf: vec![0; READ_BYTES] }
    }

    /// Sends the request of `capture` and gives the status of the whole answer. `reached` says
    /// whether the app got the request.
    ///
    /// # Errors
    /// As `request::send`.
    pub(super) async fn send(
        &mut self,
        capture: &Capture,
        limit: Duration,
        reached: impl Fn() -> bool,
    ) -> Result<u16> {
        let bytes =
            request::encode_open(&capture.request, capture.origin, &capture.op_id, self.port)?;
        let method = &capture.request.method;
        let exchange = async {
            if let Some(stream) = self.stream.take().filter(is_open) {
                // A server can close an idle connection at the moment of the next request.
                match self.exchange(stream, &bytes, method).await {
                    Err(_) if !reached() => {}
                    sent => return sent,
                }
            }
            let stream = TcpStream::connect(("127.0.0.1", self.port)).await.context(FAILED)?;
            let _ = stream.set_nodelay(true);
            // Nothing is unread when this side ends the connection, so a reset loses nothing, and
            // it leaves no port in TIME_WAIT.
            let _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
            self.exchange(stream, &bytes, method).await
        };
        tokio::time::timeout(limit, exchange)
            .await
            .with_context(|| format!("the app did not answer within {} ms", limit.as_millis()))?
    }

    /// Keeps the connection only after an answer whose end the app announced.
    async fn exchange(&mut self, mut stream: TcpStream, bytes: &[u8], method: &str) -> Result<u16> {
        stream.write_all(bytes).await.context(FAILED)?;
        let mut response = Response::to(method);
        loop {
            match stream.read(&mut self.buf).await.context(FAILED)? {
                0 => return response.closed(),
                read => response.feed(&self.buf[..read])?,
            }
            if response.ended() {
                self.stream = Some(stream);
                return response.closed();
            }
        }
    }
}

/// False for a connection that the app closed, or that holds bytes that nobody asked for.
fn is_open(stream: &TcpStream) -> bool {
    matches!(stream.try_read(&mut [0]), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock)
}
