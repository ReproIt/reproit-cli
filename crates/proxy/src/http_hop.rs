//! Trace replay: a call to another service of the trace goes live to that service's local
//! replay app, not to a recorded reply. The socket is loopback to an app that `reproit` runs, so
//! it is not an upstream socket and is not counted as one.

use std::net::SocketAddr;

use reproit_record::{OpId, TraceId};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::ProxyError;
use crate::http::{Conn, Ctx, Target};
use crate::http_codec::{encode_request, encode_response, is_bodiless};
use crate::http_record::read_response;

/// A service of the trace that answers live. `host` and `port` are where the caller sent the
/// request in production (the recorded `host` header), and `addr` is the local replay app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub host: String,
    pub port: u16,
    pub addr: SocketAddr,
    /// The op of the hop's capture, which the replayed service needs in `x-reproit-op`.
    pub op: OpId,
    pub trace: Option<TraceId>,
}

/// Sends one request to the route's app and its response back to the client. `headers` are
/// already without `x-reproit-op` and hop-by-hop headers. `caller` is the op that made the call.
pub(crate) async fn hop(
    ctx: &Ctx,
    conn: &mut Conn,
    route: &Route,
    request: (&str, &Target, Vec<(String, String)>, Vec<u8>),
    caller: Option<&OpId>,
) -> Result<(), ProxyError> {
    let (method, target, mut headers, body) = request;
    headers.retain(|(n, _)| !n.eq_ignore_ascii_case("x-reproit-trace"));
    headers.retain(|(n, _)| !n.eq_ignore_ascii_case("x-reproit-parent"));
    headers.push(("x-reproit-op".to_owned(), route.op.to_string()));
    if let Some(trace) = &route.trace {
        headers.push(("x-reproit-trace".to_owned(), trace.to_string()));
    }
    if let Some(caller) = caller {
        headers.push(("x-reproit-parent".to_owned(), caller.to_string()));
    }
    headers.push(("connection".to_owned(), "close".to_owned()));
    ctx.stats.add_call();
    let Ok(io) = TcpStream::connect(route.addr).await else {
        return conn.write_status(502).await;
    };
    let mut up = Conn::new(Box::new(io));
    up.io.write_all(&encode_request(method, &target.path, &headers, &body)).await?;
    let Ok((status, reply_headers, reply_body)) = read_response(&mut up, method).await else {
        return conn.write_status(502).await;
    };
    let bytes = encode_response(status, &reply_headers, &reply_body, is_bodiless(method, status));
    Ok(conn.io.write_all(&bytes).await?)
}
