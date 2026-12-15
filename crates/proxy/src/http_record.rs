//! HTTP record mode: the only HTTP code that opens upstream sockets. Each request gets its own
//! upstream connection with `connection: close`, so a response that ends at close is framed
//! correctly and no request is ever sent twice on a stale keep-alive connection.

use reproit_record::{Body, Call, OpId, Protocol, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};

use crate::http::{Conn, Ctx, Target};
use crate::http_codec::{
    clean_headers, encode_request, encode_response, is_bodiless, parse_response_head,
    response_body_kind,
};
use crate::tls::connect_tls;
use crate::{Io, MAX_FRAME_BYTES};
use crate::{ProxyError, connect_upstream};

async fn open(ctx: &Ctx, target: &Target) -> Result<Box<dyn Io>, ProxyError> {
    let tcp = connect_upstream(&target.addr(), &ctx.stats).await?;
    if target.https {
        Ok(Box::new(connect_tls(tcp, &target.host).await?))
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
        let Ok(io) = open(ctx, target).await else { return None };
        let mut up = Conn::new(io);
        let mut sent = headers.clone();
        sent.push(("connection".to_owned(), "close".to_owned()));
        let request = encode_request(method, &target.path, &sent, &body);
        let response = match up.io.write_all(&request).await {
            Ok(()) => read_response(&mut up, method).await,
            Err(err) => Err(err.into()),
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
        Err(_) => {
            // Not followable: `up.buf` holds every byte of the response so far, so pass them
            // on and relay the rest unchanged.
            ctx.stats.add_fail_open();
            conn.io.write_all(&up.buf).await?;
            copy_bidirectional(&mut conn.io, &mut up.io).await?;
            return Ok(false);
        }
    };
    let bytes = encode_response(status, &reply_headers, &reply_body, is_bodiless(method, status));
    let reply = Reply::Http { status, headers: reply_headers, body: Body::from_bytes(&reply_body) };
    ctx.stats.add_call();
    ctx.hub.record(attribution, reproit_record::Effect::new(call, reply), false);
    conn.io.write_all(&bytes).await?;
    Ok(true)
}

/// Runs `work` and watches the client side at the same time. Without this watch, a hung or
/// blackholed upstream holds two sockets and the request buffers after the app has gone, and an
/// outage then runs the proxy out of file descriptors. Bytes that a pipelining client sends
/// meanwhile stay in `conn.buf`, up to the frame limit. Returns `None` when the client closed.
async fn until_client_closes<T>(conn: &mut Conn, work: impl Future<Output = T>) -> Option<T> {
    let watch = async {
        let mut chunk = [0u8; 8192];
        loop {
            if conn.buf.len() > MAX_FRAME_BYTES {
                return std::future::pending().await;
            }
            match conn.io.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => conn.buf.extend_from_slice(&chunk[..n]),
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
    let (head, raw) = loop {
        let (head, raw) = up
            .head(parse_response_head)
            .await?
            .ok_or(ProxyError::Malformed("upstream closed before a response"))?;
        // Interim responses (100 Continue): the proxy already answered the client itself.
        if !(100..200).contains(&head.status) || head.status == 101 {
            break (head, raw);
        }
    };
    if !(200..=599).contains(&head.status) {
        up.buf.splice(0..0, raw);
        return Err(ProxyError::Unsupported("response status"));
    }
    let kind = response_body_kind(method, head.status, &head.headers);
    match kind {
        Ok(kind) => match up.body(kind).await {
            Ok(body) => {
                let (_, headers) = clean_headers(&head.headers);
                Ok((head.status, headers, body))
            }
            Err(err) => {
                up.buf.splice(0..0, raw);
                Err(err)
            }
        },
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
    let mut up = open(ctx, target).await?;
    up.write_all(raw_head).await?;
    up.write_all(&conn.buf).await?;
    copy_bidirectional(&mut conn.io, &mut up).await?;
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
    conn.io.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
    up.write_all(&conn.buf).await?;
    copy_bidirectional(&mut conn.io, &mut up).await?;
    Ok(())
}
