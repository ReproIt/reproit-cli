//! The time limits of a connection: the idle clock that both directions share, and the bound on
//! a wait for the upstream.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::ProxyError;

/// Process-wide: the CLI sets it once at load, and passing it through every loop costs more.
static IDLE_MS: AtomicU64 = AtomicU64::new(300_000);

pub fn set_idle_timeout_ms(ms: u64) {
    IDLE_MS.store(ms, Ordering::Relaxed);
}

/// `[record] upstream_timeout_secs`, set like the idle time.
static UPSTREAM_MS: AtomicU64 = AtomicU64::new(30_000);

pub fn set_upstream_timeout_ms(ms: u64) {
    UPSTREAM_MS.store(ms, Ordering::Relaxed);
}

/// Bounds an HTTP wait on the upstream (connect, send, response head), so that a server that
/// accepts and never answers costs the app one error response, not a stalled call.
pub(crate) async fn within<T>(
    work: impl Future<Output = Result<T, ProxyError>>,
) -> Result<T, ProxyError> {
    tokio::time::timeout(upstream_timeout(), work).await.map_err(|_| ProxyError::Timeout)?
}

pub(crate) fn upstream_timeout() -> Duration {
    Duration::from_millis(UPSTREAM_MS.load(Ordering::Relaxed))
}

/// The time a connection may go without a byte, `[proxy] idle_timeout_secs`.
pub(crate) fn idle() -> Duration {
    Duration::from_millis(IDLE_MS.load(Ordering::Relaxed))
}

/// What a read gave. An idle timeout is not an end of stream: a body that ends when its
/// connection closes is complete at `End` and cut short at `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    Data,
    End,
    Idle,
}

/// Shared by both directions of a connection, which closes after one to two idle times without a
/// byte.
#[derive(Default)]
pub(crate) struct Activity(AtomicBool);

impl Activity {
    pub(crate) async fn read<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> std::io::Result<Read> {
        Ok(match self.watch(reader.read_buf(buf)).await.transpose()? {
            None => Read::Idle,
            Some(0) => Read::End,
            Some(_) => Read::Data,
        })
    }

    /// Waits for `work`, or gives up with `None` after one to two idle times in which nothing
    /// that shares this clock made progress.
    pub(crate) async fn watch<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let (idle, mut work) = (idle(), std::pin::pin!(work));
        loop {
            if let Ok(done) = tokio::time::timeout(idle, &mut work).await {
                self.0.store(true, Ordering::Relaxed);
                return Some(done);
            }
            if !self.0.swap(false, Ordering::Relaxed) {
                return None;
            }
        }
    }
}
