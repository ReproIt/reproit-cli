//! HTTP record mode: the only HTTP code that opens upstream sockets. Each request gets its own
//! upstream connection with `connection: close`, so a response that ends at close is framed
//! correctly and no request is ever sent twice on a stale keep-alive connection.

use reproit_record::{Body, Call, Effect, OpId, Protocol, Reply};
use tokio::io::AsyncWriteExt;

use crate::http::{Conn, Ctx, Target};
use crate::http_codec::{
    BodyFollow, BodyKind, Framing, ResponseHead, clean_headers, encode_head, encode_piece,
    encode_request, parse_response_head, response_body_kind, without_proxy_headers,
};
use crate::pump::{Activity, READ_CHUNK, relay_pair, within};
use crate::tls::connect_tls;
use crate::{Attribution, Io, MAX_FRAME_BYTES};
use crate::{ProxyError, connect_upstream, handshake};

/// The reply to `CONNECT` that starts a tunnel, in record mode and for an intercepted one.
pub(crate) const CONNECT_ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

async fn open_upstream(ctx: &Ctx, target: &Target) -> Result<Box<dyn Io>, ProxyError> {
    let addr = target.addr();
    let tcp = connect_upstream(&addr, &ctx.stats).await?;
    if target.https {
        let tls = connect_tls(tcp, &target.host, ctx.proxy.upstream_tls.as_deref(), false);
        Ok(Box::new(handshake(&addr, &ctx.stats, tls).await?))
    } else {
        Ok(Box::new(tcp))
    }
}

/// A call that `attribute` opened in the engine, which waits for open calls at op end. Every
/// path ends it exactly once: `record` with the reply the app got, `lose` when the call happened
/// and cannot be recorded, or `release` on drop (the app closed first).
pub(crate) struct OpenCall<'a> {
    ctx: &'a Ctx,
    attribution: Option<Attribution>,
}

impl<'a> OpenCall<'a> {
    pub(crate) fn new(ctx: &'a Ctx, tag: Option<&OpId>) -> Self {
        Self { ctx, attribution: Some(ctx.hub.attribute(Protocol::Http, tag)) }
    }

    pub(crate) fn record(mut self, call: Call, reply: Reply) {
        if let Some(attribution) = self.attribution.take() {
            self.ctx.stats.add_call();
            self.ctx.hub.record(attribution, Effect::new(call, reply), false);
        }
    }

    /// Ends a call that the capture of its op now misses.
    pub(crate) fn lose(&mut self) {
        if let Some(attribution) = self.attribution.take() {
            self.ctx.hub.release_lost(attribution);
        }
    }
}

impl Drop for OpenCall<'_> {
    fn drop(&mut self) {
        if let Some(attribution) = self.attribution.take() {
            self.ctx.hub.release(attribution);
        }
    }
}

/// Forwards one request, records it with its response, and passes the response on as it
/// arrives. `http10` is a client that cannot take a chunked body. Returns false when the client
/// connection must end.
pub(crate) async fn exchange(
    ctx: &Ctx,
    conn: &mut Conn,
    target: &Target,
    (method, headers, body): (&str, Vec<(String, String)>, Vec<u8>),
    (tag, http10): (Option<&OpId>, bool),
) -> Result<bool, ProxyError> {
    let mut open = OpenCall::new(ctx, tag);
    let upstream = async {
        let Ok(io) = open_upstream(ctx, target).await else { return None };
        let mut up = Conn::new(io);
        let mut sent = headers.clone();
        sent.push(("connection".to_owned(), "close".to_owned()));
        let request = encode_request(method, &target.path, &sent, &body);
        let head = match within(async { Ok(up.io.write_all(&request).await?) }).await {
            Ok(()) => read_head(&mut up, method).await,
            Err(err) => Err(err),
        };
        Some((up, head))
    };
    // The app reset the connection (it gave up on the request): end the upstream wait too.
    let Some(done) = until_client_closes(conn, upstream).await else { return Ok(false) };
    let url = target.url.clone();
    let call =
        Call::Http { method: method.to_owned(), url, headers, body: Body::from_bytes(&body) };
    let empty = BodyKind::Length(0);
    let (mut up, status, reply_headers, kind) = match done {
        Some((up, Ok((head, kind)))) => {
            (Some(up), head.status, clean_headers(&head.headers).1, kind)
        }
        Some((_, Err(ProxyError::Io(err)))) => {
            open.lose();
            return Err(err.into());
        }
        // The proxy's own status is what the app got, so replay gives it too.
        None => (None, 502, Vec::new(), empty),
        Some((_, Err(ProxyError::Timeout))) => (None, 504, Vec::new(), empty),
        Some((mut up, Err(_))) => {
            // Not followable: `up.buf` holds every byte of the response so far, so pass them
            // on and relay the rest unchanged. The relay can last long, and the call ends now.
            open.lose();
            ctx.stats.add_fail_open();
            conn.io.write_all(&up.buf).await?;
            relay_pair(&mut conn.io, &mut up.io, None).await?;
            return Ok(false);
        }
    };
    let framing = match kind {
        BodyKind::Empty => Framing::AsIs,
        BodyKind::Length(len) => Framing::Length(len),
        BodyKind::Chunked | BodyKind::UntilClose if http10 => Framing::Close,
        BodyKind::Chunked | BodyKind::UntilClose => Framing::Chunked,
    };
    let head = encode_head(status, &reply_headers, framing);
    let (payload, tail) = match &mut up {
        Some(up) => {
            conn.io.write_all(&head).await?;
            // A body cut short ends the connection, which tells the app, and loses the call.
            let Some(streamed) = stream_body(ctx, (conn, up), kind, framing, &mut open).await?
            else {
                return Ok(false);
            };
            streamed
        }
        None => (Vec::new(), head),
    };
    let body = Body::from_bytes(&payload);
    let reply = Reply::Http { status, headers: reply_headers, body, trailers: Vec::new() };
    open.record(call, reply);
    conn.io.write_all(&tail).await?;
    Ok(framing != Framing::Close)
}

/// Passes a response body on as each read arrives, so that a stream (server-sent events, a long
/// poll, a download) reaches the app live, with no deadline but the idle time. Keeps the payload
/// for the recording up to the frame limit, and past it ends the call as lost. Returns
/// the payload and the last bytes for the app, which go out after the call is recorded, or
/// `None` when the body was cut short.
async fn stream_body(
    ctx: &Ctx,
    (conn, up): (&mut Conn, &mut Conn),
    kind: BodyKind,
    framing: Framing,
    open: &mut OpenCall<'_>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>, ProxyError> {
    let (mut follow, act) = (BodyFollow::new(kind), Activity::default());
    let (mut payload, mut piece, mut out) = (Vec::new(), Vec::new(), Vec::new());
    loop {
        let fed = follow.feed(&up.buf, &mut piece);
        up.buf.clear();
        if open.attribution.is_some() && payload.len() + piece.len() > MAX_FRAME_BYTES {
            // Too large to record, as in a fail-open relay, but the app still gets all of it.
            payload = Vec::new();
            open.lose();
            ctx.stats.add_fail_open();
        }
        if open.attribution.is_some() {
            payload.extend_from_slice(&piece);
        }
        encode_piece(framing, &piece, &mut out);
        piece.clear();
        if fed.is_err() {
            open.lose();
            return Ok(None);
        }
        if follow.ended() {
            break;
        }
        conn.io.write_all(&out).await?;
        conn.io.flush().await?;
        out.clear();
        up.buf.reserve(READ_CHUNK);
        match act.read(&mut up.io, &mut up.buf).await {
            Ok(0) if follow.ends_at_close() => break,
            Ok(0) | Err(_) => {
                open.lose();
                return Ok(None);
            }
            Ok(_) => {}
        }
    }
    if framing == Framing::Chunked {
        out.extend_from_slice(b"0\r\n\r\n");
    }
    Ok(Some((payload, out)))
}

/// Runs `work` and watches the client side at the same time. Without this watch, a hung or
/// blackholed upstream holds two sockets and the request buffers after the app has gone, and an
/// outage then runs the proxy out of file descriptors. Bytes that a pipelining client sends
/// meanwhile stay in `conn.buf`, up to the frame limit. Returns `None` when the client reset the
/// connection. An end of stream is no reset: a client may close its write half and still wait
/// for the response, and `within` bounds the wait for one that has gone.
async fn until_client_closes<T>(conn: &mut Conn, work: impl Future<Output = T>) -> Option<T> {
    let watch = async {
        let act = Activity::default();
        loop {
            if conn.buf.len() > MAX_FRAME_BYTES {
                return std::future::pending().await;
            }
            match act.read(&mut conn.io, &mut conn.buf).await {
                Ok(0) => return std::future::pending().await,
                Err(_) => return,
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

/// Reads the final response head and how its body is framed. On error `up.buf` holds every byte
/// of the response so far, for a fail-open relay.
async fn read_head(up: &mut Conn, method: &str) -> Result<(ResponseHead, BodyKind), ProxyError> {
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
    let kind = if (200..=599).contains(&head.status) {
        response_body_kind(method, head.status, &head.headers)
    } else {
        Err(ProxyError::Unsupported("response status"))
    };
    if kind.is_err() {
        up.buf.splice(0..0, raw);
    }
    Ok((head, kind?))
}

/// Reads a whole response, for a trace hop.
pub(crate) async fn read_response(up: &mut Conn, method: &str) -> Result<Response, ProxyError> {
    let (head, kind) = read_head(up, method).await?;
    let body = up.body(kind).await?;
    Ok((head.status, clean_headers(&head.headers).1, body))
}

/// Relays what the proxy does not record to the upstream as it is, then both ways until either
/// side closes. With `raw_head`, which comes with the op tag of that head, that is a request it
/// cannot record (upgrade, oversize body, unknown framing, or a connection over the cap). Without
/// it, it is a `CONNECT` with no CA: a raw byte tunnel that gets its 200 first and never uses TLS.
pub(crate) async fn tunnel(
    ctx: &Ctx,
    conn: &mut Conn,
    target: &Target,
    raw_head: Option<(&[u8], Option<&OpId>)>,
) -> Result<(), ProxyError> {
    ctx.stats.add_fail_open();
    let mut up = if let Some((head, tag)) = raw_head {
        // The relay can last long, so the call ends before it starts.
        OpenCall::new(ctx, tag).lose();
        let mut up = open_upstream(ctx, target).await?;
        // Proxy credentials are for this proxy only, never for the origin.
        up.write_all(&without_proxy_headers(head)).await?;
        up
    } else {
        let up: Box<dyn Io> = Box::new(connect_upstream(&target.addr(), &ctx.stats).await?);
        conn.io.write_all(CONNECT_ESTABLISHED).await?;
        up
    };
    up.write_all(&conn.buf).await?;
    relay_pair(&mut conn.io, &mut up, None).await?;
    Ok(())
}
