//! HTTP record mode: the only HTTP code that opens upstream sockets. Each request gets its own
//! upstream connection with `connection: close`, so a response that ends at close is framed
//! correctly and no request is ever sent twice on a stale keep-alive connection.

use reproit_record::{Body, Call, Effect, OpId, Protocol, Reply};
use tokio::io::AsyncWriteExt;

use crate::http::{Conn, Ctx, Target};
use crate::http_codec::{
    clean_headers, encode_request, encode_response, is_bodiless, parse_response_head,
    response_body_kind,
};
use crate::pump::{Activity, relay_pair, within};
use crate::tls::connect_tls;
use crate::{Io, MAX_FRAME_BYTES};
use crate::{ProxyError, connect_upstream};

/// The reply to `CONNECT` that starts a tunnel, in record mode and for an intercepted one.
pub(crate) const CONNECT_ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

async fn open(ctx: &Ctx, target: &Target) -> Result<Box<dyn Io>, ProxyError> {
    let tcp = connect_upstream(&target.addr(), &ctx.stats).await?;
    if target.https {
        Ok(Box::new(connect_tls(tcp, &target.host, ctx.upstream_tls.as_deref()).await?))
    } else {
        Ok(Box::new(tcp))
    }
}

/// Forwards one request, records it with its response, and writes the response back.
/// Returns false when the client connection must end (after a fail-open relay).
pub(crate) async fn exchange(
    ctx: &Ctx,
    conn: &mut Conn,
    target: &Target,
    call: Call,
    body: Vec<u8>,
    tag: Option<&OpId>,
) -> Result<bool, ProxyError> {
    let attribution = ctx.hub.attribute(Protocol::Http, tag);
    let Call::Http { method, headers, .. } = &call else {
        return Err(ProxyError::Unsupported("not an HTTP call"));
    };
    let upstream = async {
        let Ok(io) = within(open(ctx, target)).await else { return None };
        let mut up = Conn::new(io);
        let mut sent = headers.clone();
        sent.push(("connection".to_owned(), "close".to_owned()));
        let request = encode_request(method, &target.path, &sent, &body);
        let response = match within(async { Ok(up.io.write_all(&request).await?) }).await {
            Ok(()) => read_response(&mut up, method).await,
            Err(err) => Err(err),
        };
        Some((up, response))
    };
    // The app gave up on the request (its own timeout) and closed: end the upstream wait too.
    let Some(done) = until_client_closes(conn, upstream).await else { return Ok(false) };
    let Some((mut up, response)) = done else {
        conn.write_status(502).await?;
        return Ok(true);
    };
    let (status, reply_headers, reply_body) = match response {
        Ok(response) => response,
        Err(ProxyError::Io(err)) => return Err(err.into()),
        Err(ProxyError::Timeout) => return conn.write_status(504).await.map(|()| true),
        Err(_) => {
            // Not followable: `up.buf` holds every byte of the response so far, so pass them
            // on and relay the rest unchanged.
            ctx.stats.add_fail_open();
            conn.io.write_all(&up.buf).await?;
            relay_pair(&mut conn.io, &mut up.io).await?;
            return Ok(false);
        }
    };
    let bytes = encode_response(status, &reply_headers, &reply_body, is_bodiless(method, status));
    let reply = Reply::Http { status, headers: reply_headers, body: Body::from_bytes(&reply_body) };
    ctx.stats.add_call();
    ctx.hub.record(attribution, Effect::new(call, reply), false);
    conn.io.write_all(&bytes).await?;
    Ok(true)
}

/// Runs `work` and watches the client side at the same time. Without this watch, a hung or
/// blackholed upstream holds two sockets and the request buffers after the app has gone, and an
/// outage then runs the proxy out of file descriptors. Bytes that a pipelining client sends
/// meanwhile stay in `conn.buf`, up to the frame limit. Returns `None` when the client closed.
async fn until_client_closes<T>(conn: &mut Conn, work: impl Future<Output = T>) -> Option<T> {
    let watch = async {
        let act = Activity::default();
        loop {
            if conn.buf.len() > MAX_FRAME_BYTES {
                return std::future::pending().await;
            }
            match act.read(&mut conn.io, &mut conn.buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    };
    tokio::select! {
        out = work => Some(out),
        () = watch => None,
    }
}

type Response = (u16, Vec<(String, String)>, Vec<u8>);

pub(crate) async fn read_response(up: &mut Conn, method: &str) -> Result<Response, ProxyError> {
    let (head, raw) = within(async {
        loop {
            let (head, raw) = up
                .head(parse_response_head)
                .await?
                .ok_or(ProxyError::Malformed("upstream closed before a response"))?;
            // Interim responses (100 Continue): the proxy already answered the client itself.
            if !(100..200).contains(&head.status) || head.status == 101 {
                return Ok((head, raw));
            }
        }
    })
    .await?;
    let body = if (200..=599).contains(&head.status) {
        match response_body_kind(method, head.status, &head.headers) {
            Ok(kind) => up.body(kind).await,
            Err(err) => Err(err),
        }
    } else {
        Err(ProxyError::Unsupported("response status"))
    };
    match body {
        Ok(body) => Ok((head.status, clean_headers(&head.headers).1, body)),
        Err(err) => {
            up.buf.splice(0..0, raw);
            Err(err)
        }
    }
}

/// Relays a request the proxy cannot record (upgrade, oversize body, unknown framing) to its
/// upstream unchanged, then relays both ways until either side closes.
pub(crate) async fn tunnel(
    ctx: &Ctx,
    conn: &mut Conn,
    raw_head: &[u8],
    target: &Target,
) -> Result<(), ProxyError> {
    ctx.stats.add_fail_open();
    let mut up = within(open(ctx, target)).await?;
    up.write_all(raw_head).await?;
    up.write_all(&conn.buf).await?;
    relay_pair(&mut conn.io, &mut up).await?;
    Ok(())
}

/// `CONNECT` without a CA in record mode: a raw byte tunnel, which records nothing.
pub(crate) async fn blind_tunnel(
    ctx: &Ctx,
    mut conn: Conn,
    origin: &Target,
) -> Result<(), ProxyError> {
    ctx.stats.add_fail_open();
    let mut up = connect_upstream(&origin.addr(), &ctx.stats).await?;
    conn.io.write_all(CONNECT_ESTABLISHED).await?;
    up.write_all(&conn.buf).await?;
    relay_pair(&mut conn.io, &mut up).await?;
    Ok(())
}
