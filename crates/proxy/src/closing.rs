//! The end of a connection that an app opens and closes again for each replayed request.
//!
//! The side of a TCP connection that closes first keeps the port for the `TIME_WAIT` period. Ten
//! thousand replays of an app with no connection pool would use up the ephemeral ports. When the
//! app closed the connection, it reads no more, so a reset in place of the last handshake frees
//! the port at once and loses no data.

use std::net::TcpStream as StdStream;
use std::time::Duration;

use socket2::SockRef;
use tokio::net::TcpStream;

/// The app can close the connection just after its last message. An app that waits for the other
/// side to close, as asyncpg does, gets the normal handshake after these waits.
const CLOSE_WAITS: [Duration; 3] =
    [Duration::ZERO, Duration::from_millis(1), Duration::from_millis(4)];

/// A second handle to an accepted socket, which outlives the one that serves it.
pub struct LateReset(Option<StdStream>);

impl LateReset {
    /// Without a second handle the connection ends with the normal handshake.
    #[must_use]
    pub fn of(stream: &TcpStream) -> Self {
        Self(SockRef::from(stream).try_clone().ok().map(StdStream::from))
    }

    /// Ends the connection. The other handle is gone, and nothing shut the socket down.
    pub async fn finish(self) {
        let Some(stream) = self.0 else { return };
        for wait in CLOSE_WAITS {
            tokio::time::sleep(wait).await;
            // The socket does not block, so an app that still has it open gives an error here.
            match stream.peek(&mut [0]) {
                Ok(0) => {
                    let _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
                    return;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket, TcpStream};

    use super::LateReset;

    /// A connection from a new port, without the option that hides a port in `TIME_WAIT`.
    async fn connect() -> (TcpStream, TcpStream, LateReset, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let app = socket.connect(listener.local_addr().unwrap()).await.unwrap();
        let (served, addr) = listener.accept().await.unwrap();
        let closing = LateReset::of(&served);
        (app, served, closing, addr)
    }

    #[tokio::test]
    async fn an_app_that_waits_for_the_close_gets_a_clean_end() {
        let (mut app, mut served, closing, _) = connect().await;
        served.write_all(b"bye").await.unwrap();
        drop(served);
        closing.finish().await;
        let mut got = Vec::new();
        app.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"bye");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_port_of_an_app_that_closed_first_is_free_at_once() {
        let (app, mut served, closing, addr) = connect().await;
        drop(app);
        assert_eq!(served.read(&mut [0]).await.unwrap(), 0);
        drop(served);
        closing.finish().await;
        for _ in 0..50 {
            if TcpSocket::new_v4().unwrap().bind(addr).is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        panic!("the port is still in use");
    }
}
