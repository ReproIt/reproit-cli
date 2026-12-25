//! Upstream sockets: the connect, the TLS handshake, and the warning when one of them fails. The
//! app sees only a closed connection then, so the warning is the only place that names the cause.

use std::future::Future;

use tokio::net::TcpStream;

use crate::activity::within;
use crate::{Io, ProxyError, Stats, UpstreamTls, warning_due};

/// Opens a TCP connection to `addr`, within the upstream timeout, and counts it. Every upstream
/// socket goes through here, so `upstream_connects` is exact.
pub(crate) async fn connect_upstream(addr: &str, stats: &Stats) -> Result<TcpStream, ProxyError> {
    stats.add_upstream_connect();
    let stream = within(async { Ok(TcpStream::connect(addr).await?) }).await;
    let stream = stream.inspect_err(|err| stats.warn_connect(addr, err))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Runs a TLS handshake with `addr` within the upstream timeout.
pub(crate) async fn handshake<T>(
    addr: &str,
    stats: &Stats,
    work: impl Future<Output = Result<T, ProxyError>>,
) -> Result<T, ProxyError> {
    within(work).await.inspect_err(|err| stats.warn_connect(addr, err))
}

/// Opens the upstream socket of a proxy whose TLS starts at the first byte (`rediss://`,
/// `tls=true`). A failed handshake ends the connection, as the real server would.
pub(crate) async fn connect_server(
    upstream: &str,
    tls: Option<&UpstreamTls>,
    stats: &Stats,
) -> std::io::Result<Box<dyn Io>> {
    let tcp = connect_upstream(upstream, stats).await.map_err(std::io::Error::other)?;
    let Some(tls) = tls else { return Ok(Box::new(tcp)) };
    let stream = handshake(upstream, stats, tls.connect(tcp)).await;
    Ok(Box::new(stream.map_err(std::io::Error::other)?))
}

impl Stats {
    /// Prints one stderr line, rate limited, when the proxy cannot reach its upstream. `addr` is
    /// `host:port` and never holds a login.
    pub(crate) fn warn_connect(&self, addr: &str, err: &ProxyError) {
        let Some((name, env)) = &self.source else { return };
        if !warning_due(&self.last_connect_warning) {
            return;
        }
        // An HTTP host comes from the app's request, so it can hold control characters.
        let addr = addr.escape_debug();
        if is_untrusted(err) {
            let addr = addr.to_string();
            let host = addr.rsplit_once(':').map_or(addr.as_str(), |(host, _)| host);
            eprintln!(
                "reproit: {host}: certificate not trusted: {err}. For a private CA, set [proxy] \
                 upstream_ca = \"ca.pem\"."
            );
            return;
        }
        let check = env.as_ref().map(|env| format!(" Check {env}.")).unwrap_or_default();
        eprintln!("reproit: {name}: cannot connect to {addr}: {err}.{check}");
    }
}

/// True when the TLS handshake failed because of the server certificate.
fn is_untrusted(err: &ProxyError) -> bool {
    let ProxyError::Io(err) = err else { return false };
    let tls = err.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>());
    matches!(tls, Some(rustls::Error::InvalidCertificate(_)))
}
