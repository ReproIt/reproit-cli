//! HTTP/2 record mode: the only HTTP/2 code that opens upstream sockets. The app's streams go
//! on one upstream HTTP/2 connection. Each stream is recorded with its response and trailers.
//! Both bodies pass on as they arrive, so a gRPC stream reaches the app live, and a copy of each
//! is kept up to the frame limit.

use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use h2::client::SendRequest;
use h2::{Reason, RecvStream, SendStream};
use http::{HeaderMap, Request, Response};
use reproit_record::{Body, Call, Reply};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;

use crate::h2::{Respond, finish, is_connection_header, next_data, push, send_status, to_pairs};
use crate::http::{Conn, Ctx, Target};
use crate::http_codec::header;
use crate::http_record::OpenCall;
use crate::pump::{idle, relay_pair, upstream_timeout, within};
use crate::tls::connect_tls;
use crate::{Io, MAX_FRAME_BYTES, ProxyError, connect_upstream};

/// One upstream HTTP/2 connection. Its driver task ends when the connection closes, and when
/// every sender is gone and no stream is open.
pub(crate) struct Upstream {
    send: SendRequest<Bytes>,
    driver: JoinHandle<()>,
}

impl Upstream {
    pub(crate) fn is_open(&self) -> bool {
        !self.driver.is_finished()
    }

    pub(crate) fn sender(&self) -> SendRequest<Bytes> {
        self.send.clone()
    }
}

/// An upstream socket that speaks HTTP/2: h2c with prior knowledge, or TLS that negotiated `h2`.
pub(crate) async fn connect(ctx: &Ctx, target: &Target) -> Result<Box<dyn Io>, ProxyError> {
    let tcp = connect_upstream(&target.addr(), &ctx.stats).await?;
    if !target.https {
        return Ok(Box::new(tcp));
    }
    let tls = connect_tls(tcp, &target.host, ctx.proxy.upstream_tls.as_deref(), true).await?;
    if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
        return Err(ProxyError::Unsupported("the upstream does not speak HTTP/2"));
    }
    Ok(Box::new(tls))
}

/// Opens the upstream connection, on `tls` when the TLS handshake already happened.
pub(crate) async fn open(
    ctx: &Ctx,
    target: &Target,
    tls: Option<Box<dyn Io>>,
) -> Result<Upstream, ProxyError> {
    within(async {
        let io = match tls {
            Some(io) => io,
            None => connect(ctx, target).await?,
        };
        let (send, conn) = h2::client::handshake(io).await?;
        let driver = tokio::spawn(async move { drop(conn.await) });
        Ok(Upstream { send, driver })
    })
    .await
}

/// Fail open for a connection the proxy cannot follow: its bytes go to the origin unchanged.
pub(crate) async fn relay(
    ctx: &Ctx,
    conn: &mut Conn,
    origin: &Target,
    up: Option<Box<dyn Io>>,
) -> Result<(), ProxyError> {
    ctx.stats.add_fail_open();
    let mut up = match up {
        Some(up) => up,
        None => within(connect(ctx, origin)).await?,
    };
    up.write_all(&conn.buf).await?;
    relay_pair(&mut conn.io, &mut up).await?;
    Ok(())
}

/// How a stream ended on the response side.
enum Outcome {
    /// The upstream answered. `body` is `None` past the frame limit. `early` is a response that
    /// started before the request ended (a bidirectional stream), which is not recorded.
    Reply {
        status: u16,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
        trailers: HeaderMap,
        early: bool,
    },
    /// The proxy answered itself: 502 or 504. Replay gives the app the same status.
    Own(u16),
    /// A side reset the stream or closed in the middle. The app saw that, and nothing is kept.
    Cut,
}

/// Forwards one stream and records it. `up` is `None` when the upstream cannot be reached.
pub(crate) async fn stream(
    ctx: Ctx,
    up: Option<SendRequest<Bytes>>,
    target: Target,
    req: Request<RecvStream>,
    respond: Respond,
) {
    let (parts, mut rx) = req.into_parts();
    let (tag, call) = crate::h2::call(&parts, &target, &[]);
    let mut open = OpenCall::new(&ctx, tag.as_ref());
    let grpc = header(&to_pairs(&parts.headers), "content-type")
        .is_some_and(|v| v.starts_with("application/grpc"));
    let mut forward = Request::from_parts(parts, ());
    forward.headers_mut().remove("x-reproit-op");
    let ended = rx.is_end_stream();
    let sent = match up {
        Some(up) => within(async { Ok(up.ready().await?) })
            .await
            .and_then(|mut up| Ok(up.send_request(forward, ended)?)),
        None => Err(ProxyError::Unsupported("no upstream")),
    };
    let req_done = AtomicBool::new(ended);
    let (head, tx) = match sent {
        Ok((head, tx)) => (Some(head), (!ended).then_some(tx)),
        Err(_) => (None, None),
    };
    let request = async {
        let copy = match tx {
            Some(mut tx) => pass(&mut rx, &mut tx).await.map(|(copy, _)| copy),
            // Without an upstream, the body is still read for the call key.
            None => read_copy(&mut rx).await,
        };
        req_done.store(true, Ordering::Release);
        copy
    };
    let response = respond_stream(respond, head, grpc, &req_done);
    let (body, outcome) = tokio::join!(request, response);
    // A stream cut on either side ends its call unrecorded, when `open` drops.
    let Ok(body) = body else { return };
    let reply = match outcome {
        Outcome::Cut => return,
        Outcome::Reply { status, headers, body: Some(body), trailers, early: false } => {
            let (headers, trailers) = (to_pairs(&headers), to_pairs(&trailers));
            Some(Reply::Http { status, headers, body: Body::from_bytes(&body), trailers })
        }
        Outcome::Own(status) => {
            Some(Reply::Http { status, headers: vec![], body: Body::default(), trailers: vec![] })
        }
        // A bidirectional stream, or a body over the frame limit: the app got all of it, and
        // nothing is recorded.
        Outcome::Reply { .. } => None,
    };
    let (Some(reply), Some(body)) = (reply, body) else {
        open.release();
        ctx.stats.add_fail_open();
        return;
    };
    let Call::Http { method, url, headers, .. } = call else { return };
    open.record(Call::Http { method, url, headers, body: Body::from_bytes(&body) }, reply);
}

/// Waits for the upstream response, passes it to the app, and returns what it was.
async fn respond_stream(
    mut respond: Respond,
    head: Option<h2::client::ResponseFuture>,
    grpc: bool,
    req_done: &AtomicBool,
) -> Outcome {
    let Some(head) = head else {
        let _ = send_status(&mut respond, 502).await;
        return Outcome::Own(502);
    };
    // A gRPC stream may send its head only with its first message, much later, so it waits up
    // to the idle time. Any other response head comes within the upstream timeout.
    let limit = if grpc { idle() } else { upstream_timeout() };
    let (parts, mut body) = match tokio::time::timeout(limit, head).await {
        Err(_) => {
            let _ = send_status(&mut respond, 504).await;
            return Outcome::Own(504);
        }
        Ok(Ok(head)) => head.into_parts(),
        Ok(Err(err)) if err.is_reset() => {
            respond.send_reset(err.reason().unwrap_or(Reason::CANCEL));
            return Outcome::Cut;
        }
        Ok(Err(_)) => {
            let _ = send_status(&mut respond, 502).await;
            return Outcome::Own(502);
        }
    };
    let early = !req_done.load(Ordering::Acquire);
    let mut headers = parts.headers.clone();
    let names: Vec<_> = headers.keys().filter(|n| is_connection_header(n)).cloned().collect();
    for name in names {
        headers.remove(name);
    }
    let ended = body.is_end_stream();
    let mut out = Response::new(());
    *out.status_mut() = parts.status;
    *out.headers_mut() = headers.clone();
    let Ok(mut tx) = respond.send_response(out, ended) else { return Outcome::Cut };
    let (copy, trailers) = if ended {
        (Some(Vec::new()), HeaderMap::new())
    } else {
        match pass(&mut body, &mut tx).await {
            Ok(passed) => passed,
            Err(_) => return Outcome::Cut,
        }
    };
    Outcome::Reply { status: parts.status.as_u16(), headers, body: copy, trailers, early }
}

/// Passes one body from `rx` to `tx` as it arrives, then its trailers. Returns a copy of the
/// body (`None` past the frame limit) and the trailers. An error resets the other side too.
async fn pass(
    rx: &mut RecvStream,
    tx: &mut SendStream<Bytes>,
) -> Result<(Option<Vec<u8>>, HeaderMap), h2::Error> {
    let moved = async {
        let mut copy = Some(Vec::new());
        while let Some(chunk) = next_data(rx).await? {
            copy = copy.filter(|c| c.len() + chunk.len() <= MAX_FRAME_BYTES);
            if let Some(copy) = &mut copy {
                copy.extend_from_slice(&chunk);
            }
            push(tx, chunk).await?;
        }
        let trailers = rx.trailers().await?.unwrap_or_default();
        finish(tx, trailers.clone())?;
        Ok((copy, trailers))
    };
    let result: Result<_, h2::Error> = moved.await;
    if let Err(err) = &result {
        tx.send_reset(err.reason().unwrap_or(Reason::CANCEL));
    }
    result
}

/// Reads a request body that has nowhere to go, for its key. `None` past the frame limit.
async fn read_copy(rx: &mut RecvStream) -> Result<Option<Vec<u8>>, h2::Error> {
    let mut copy = Some(Vec::new());
    while let Some(chunk) = next_data(rx).await? {
        copy = copy.filter(|c| c.len() + chunk.len() <= MAX_FRAME_BYTES);
        if let Some(copy) = &mut copy {
            copy.extend_from_slice(&chunk);
        }
    }
    Ok(copy)
}
