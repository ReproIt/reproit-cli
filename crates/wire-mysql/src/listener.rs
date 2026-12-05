//! The replay sandbox allows only Unix sockets in the replay directory. The
//! MySQL drivers have no Unix socket on Windows, so there the server listens
//! on loopback, and the rows replay only without the sandbox.

use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

/// Where a driver connects. Each driver adapter makes its own connect
/// options from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// The path of a Unix socket.
    Unix(PathBuf),
    /// A TCP port on `127.0.0.1`.
    Tcp(u16),
}

/// A listener for one connection. A Unix socket is removed when the
/// listener is dropped.
pub struct Listener(Inner);

enum Inner {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, PathBuf),
    Tcp(TcpListener),
}

/// A connection that a listener accepted.
pub(crate) trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

impl Listener {
    /// Listens on a Unix socket in `dir` on Unix, and on loopback on
    /// Windows. Call it in a Tokio runtime. The socket name is short,
    /// because a socket path has at most about 100 bytes.
    pub fn bind(dir: &Path) -> io::Result<(Listener, Endpoint)> {
        #[cfg(unix)]
        {
            use std::sync::atomic::{AtomicU32, Ordering};
            /// Names tried before a bind gives up: a name is taken by a process
            /// that ended without removing it, or by another process.
            const NAMES_TRIED: usize = 64;
            static NEXT_NAME: AtomicU32 = AtomicU32::new(1);
            let mut last = io::Error::other("no socket name");
            for _ in 0..NAMES_TRIED {
                let number = NEXT_NAME.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!(".s.mysql.{number}"));
                match tokio::net::UnixListener::bind(&path) {
                    Ok(inner) => {
                        let endpoint = Endpoint::Unix(path.clone());
                        return Ok((Listener(Inner::Unix(inner, path)), endpoint));
                    }
                    Err(error) if error.kind() == io::ErrorKind::AddrInUse => last = error,
                    Err(error) => return Err(error),
                }
            }
            Err(last)
        }
        #[cfg(not(unix))]
        {
            let _ = dir; // loopback needs no directory
            Listener::bind_loopback()
        }
    }

    /// Listens on a free TCP port on `127.0.0.1`. Call it in a Tokio runtime.
    pub fn bind_loopback() -> io::Result<(Listener, Endpoint)> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let inner = Inner::Tcp(TcpListener::from_std(listener)?);
        Ok((Listener(inner), Endpoint::Tcp(port)))
    }

    pub(crate) async fn accept(&self) -> io::Result<Box<dyn Socket>> {
        Ok(match &self.0 {
            #[cfg(unix)]
            Inner::Unix(listener, _) => Box::new(listener.accept().await?.0),
            Inner::Tcp(listener) => Box::new(listener.accept().await?.0),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Inner::Unix(_, path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}
