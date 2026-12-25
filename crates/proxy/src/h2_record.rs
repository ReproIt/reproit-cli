//! HTTP/2 record mode: the only HTTP/2 code that opens upstream sockets. The app's streams go
//! on one upstream HTTP/2 connection. Each stream is recorded with its response and trailers.
//! Both bodies pass on as they arrive, so a gRPC stream reaches the app live, and a copy of each
//! is kept up to the frame limit.

use std::future::poll_fn;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use bytes::Bytes;
use h2::client::{ResponseFuture, SendRequest};
use h2::{Reason, RecvStream, SendStream};
use http::{HeaderMap, Request, Response};
use reproit_record::{Body, Call, Reply};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep};

use crate::activity::{Activity, idle, upstream_timeout, within};
use crate::h2::{Respond, finish, is_connection_header, next_data, push, send_status, to_pairs};
use crate::http::{Conn, Ctx, Target};
use crate::http_codec::header;
use crate::http_record::OpenCall;
use crate::pump::relay_pair;
use crate::tls::connect_tls;
use crate::{Io, MAX_FRAME_BYTES, ProxyError, connect_upstream};

/// The upstream HTTP/2 connection of one app connection, opened on first use and replaced when
/// it takes no new stream (closed, or after GOAWAY). Streams on the old one finish there.
pub(crate) struct Pool(Mutex<Link>);

/// The open connection, and the TLS stream that the first open uses.
type Link = (Option<SendRequest<Bytes>>, Option<Box<dyn Io>>);

impl Pool {
    /// `tls` is a connection whose TLS handshake already happened, for the first open.
    pub(crate) fn new(tls: Option<Box<dyn Io>>) -> Self {
        Self(Mutex::new((None, tls)))
    }

    async fn sender(&self, ctx: &Ctx, origin: &Target) -> Result<SendRequest<Bytes>, ProxyError> {
        let mut state = self.0.lock().await;
        let (send, tls) = &mut *state;
        if let Some(open) = send
            && let Ok(ready) = open.clone().ready().await
        {
            return Ok(ready);
        }
        let io = match tls.take() {
            Some(io) => io,
            None => connect(ctx, origin).await?,
        };
        let (new, conn) = h2::client::handshake(io).await?;
        tokio::spawn(async move { drop(conn.await) });
        *send = Some(new.clone());
        Ok(new.ready().await?)
    }
}

/// An upstream socket that speaks HTTP/2: h2c with prior knowledge, or TLS that negotiated `h2`.
pub(crate) async fn connect(ctx: &Ctx, target: &Target) -> Result<Box<dyn Io>, ProxyError> {
    let tcp = connect_upstream(&target.addr(), &ctx.stats).await?;
    if !target.https {
        return Ok(Box::new(tcp));
    }
    let tls = connect_tls(tcp, &target.host, ctx.proxy.upstream_tls.as_deref(), true);
    // No warning: an origin without `h2` refuses here, and the HTTP/1.1 path then connects.
    let tls = within(tls).await?;
    if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
        return Err(ProxyError::Unsupported("the upstream does not speak HTTP/2"));
    }
    Ok(Box::new(tls))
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
        None => connect(ctx, origin).await?,
    };
    up.write_all(&conn.buf).await?;
    relay_pair(&mut conn.io, &mut up, None).await?;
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
        last: Last,
    },
    /// The proxy answers itself: 502 or 504. Replay gives the app the same status.
    Own(u16, Last),
    /// The app reset the stream, so it needs no reply.
    Cancelled,
    /// The upstream reset the stream, closed in the middle, or went quiet. The app saw that, and
    /// replay has no reply that does the same, so the op misses this call.
    Cut,
}

/// What ends the response for the app. It goes out after the call is recorded, because the op of an
/// app that has its whole reply can end at once.
enum Last {
    /// The app has it: its request is still going up, and it must not wait for that.
    Sent,
    Status(u16),
    /// A response without a body or trailers.
    Head(Response<()>),
    Trailers(SendStream<Bytes>, HeaderMap),
}

impl Last {
    /// An error means that the app has closed the stream, and it then needs no reply.
    async fn send(self, respond: &mut Respond) {
        let _ = match self {
            Self::Sent => Ok(()),
            Self::Status(status) => send_status(respond, status).await,
            Self::Head(head) => respond.send_response(head, true).map(drop),
            Self::Trailers(mut tx, trailers) => finish(&mut tx, trailers),
        };
    }
}

/// True when the server cannot have processed the stream (RFC 9113, 8.7): it is above the last
/// stream ID of a GOAWAY, it was never sent after one, or the server refused it.
fn unprocessed(err: &h2::Error) -> bool {
    let refused = err.is_reset() && err.reason() == Some(Reason::REFUSED_STREAM);
    err.is_remote() && (err.is_go_away() || refused)
}

/// The request body of one stream. It is kept up to the frame limit, for the call key and so
/// that a stream the server did not process can be sent again.
struct Upload {
    rx: RecvStream,
    copy: Option<Vec<u8>>,
    /// Set when the app's body ended.
    trailers: Option<HeaderMap>,
}

impl Upload {
    /// Sends the body so far and then the rest to `tx`, or only reads it without one. An error
    /// resets `tx`.
    async fn send(
        &mut self,
        mut tx: Option<SendStream<Bytes>>,
        act: &Activity,
    ) -> Result<(), h2::Error> {
        let moved = async {
            if let (Some(tx), Some(copy)) = (&mut tx, &self.copy) {
                push(tx, Bytes::copy_from_slice(copy), act).await?;
            }
            if self.trailers.is_none() {
                let rest = pass(&mut self.rx, tx.as_mut(), &mut self.copy, act, false).await?;
                self.trailers = Some(rest);
            }
            match (&mut tx, &self.trailers) {
                (Some(tx), Some(trailers)) => finish(tx, trailers.clone()),
                _ => Ok(()),
            }
        };
        let result: Result<(), h2::Error> = moved.await;
        if let (Err(err), Some(tx)) = (&result, &mut tx) {
            tx.send_reset(err.reason().unwrap_or(Reason::CANCEL));
        }
        result
    }
}

/// Forwards one stream and records it. A stream the server did not process is sent once more.
/// A stream the app cancels is reset upstream and not recorded, since it got no reply. One that
/// the upstream cuts is a lost call, so the capture of its op is dropped as incomplete.
pub(crate) async fn stream(
    ctx: Ctx,
    (pool, origin): (Arc<Pool>, Target),
    target: Target,
    req: Request<RecvStream>,
    mut respond: Respond,
) {
    let (parts, rx) = req.into_parts();
    let (tag, call) = crate::h2::call(&parts, &target, &[]);
    let mut open = OpenCall::new(&ctx, tag.as_ref());
    let grpc = header(&to_pairs(&parts.headers), "content-type")
        .is_some_and(|v| v.starts_with("application/grpc"));
    let mut forward = Request::from_parts(parts, ());
    forward.headers_mut().remove("x-reproit-op");
    let bodiless = rx.is_end_stream();
    let trailers = bodiless.then(HeaderMap::new);
    let mut upload = Upload { rx, copy: Some(Vec::new()), trailers };
    let act = Activity::default();
    let mut last = false;
    let (outcome, uploaded) = loop {
        let sent = within(async {
            let mut up = pool.sender(&ctx, &origin).await?;
            Ok(up.send_request(forward.clone(), bodiless))
        })
        .await;
        match sent {
            Ok(Ok((head, tx))) => {
                let body = upload.send((!bodiless).then_some(tx), &act);
                // A body over the limit is not all kept, so it cannot be sent again.
                if let Some(done) = exchange(&mut respond, head, body, (grpc, last), &act).await {
                    break done;
                }
                if upload.copy.is_none() {
                    break (Outcome::Own(502, Last::Status(502)), true);
                }
            }
            Ok(Err(err)) if !last && unprocessed(&err) => {}
            _ => {
                let _ = send_status(&mut respond, 502).await;
                // Only the app sends here, so an error is its own reset.
                let read = upload.send(None, &act).await;
                break (read.map_or(Outcome::Cancelled, |()| Outcome::Own(502, Last::Sent)), true);
            }
        }
        last = true;
    };
    let (reply, last) = match outcome {
        // The call ends as given up when `open` drops.
        Outcome::Cancelled => return,
        _ if !uploaded => return open.lose(),
        Outcome::Cut => return open.lose(),
        Outcome::Reply { status, headers, body: Some(body), trailers, early: false, last } => {
            let (headers, trailers) = (to_pairs(&headers), to_pairs(&trailers));
            let body = Body::from_bytes(&body);
            (Some(Reply::Http { status, headers, body, trailers }), last)
        }
        Outcome::Own(status, last) => {
            let body = Body::default();
            (Some(Reply::Http { status, headers: vec![], body, trailers: vec![] }), last)
        }
        // A bidirectional stream, or a body over the frame limit: the app got all of it, and
        // nothing is recorded.
        Outcome::Reply { last, .. } => (None, last),
    };
    match (reply, upload.copy, call) {
        (Some(reply), Some(body), Call::Http { method, url, headers, .. }) => {
            let body = Body::from_bytes(&body);
            open.record(Call::Http { method, url, headers, body }, reply);
        }
        _ => open.fail_open(),
    }
    last.send(&mut respond).await;
}

/// Sends the request body while it waits for the response, and passes the response to the app.
/// Returns what the response was and whether the body went through, or `None` when the server
/// did not process the stream, the app has seen nothing of it, and this is not the `last` send.
async fn exchange(
    respond: &mut Respond,
    head: ResponseFuture,
    body: impl Future<Output = Result<(), h2::Error>>,
    (grpc, last): (bool, bool),
    act: &Activity,
) -> Option<(Outcome, bool)> {
    let (mut head, mut body) = (pin!(head), pin!(body));
    // A gRPC stream may send its head only with its first message, much later, so it waits up
    // to the idle time. Any other head comes within the upstream timeout. Both count from the
    // end of the request: until then the idle time bounds the upload.
    let limit = if grpc { idle() } else { upstream_timeout() };
    let mut timer = pin!(sleep(limit));
    let mut uploaded = None;
    let head = loop {
        tokio::select! {
            biased;
            _ = poll_fn(|cx| respond.poll_reset(cx)) => {
                return Some((Outcome::Cancelled, false));
            }
            sent = &mut body, if uploaded.is_none() => {
                uploaded = Some(sent.is_ok());
                timer.as_mut().reset(Instant::now() + limit);
            }
            head = &mut head => break Some(head),
            () = &mut timer, if uploaded.is_some() => break None,
        }
    };
    let early = uploaded.is_none();
    let response = async {
        match head {
            None => Some(Outcome::Own(504, Last::Status(504))),
            Some(Ok(head)) => Some(forward_response(respond, head, early, act).await),
            Some(Err(err)) if !last && unprocessed(&err) => None,
            Some(Err(err)) if err.is_reset() => {
                respond.send_reset(err.reason().unwrap_or(Reason::CANCEL));
                Some(Outcome::Cut)
            }
            Some(Err(_)) if early => {
                let _ = send_status(respond, 502).await;
                Some(Outcome::Own(502, Last::Sent))
            }
            Some(Err(_)) => Some(Outcome::Own(502, Last::Status(502))),
        }
    };
    let mut response = pin!(response);
    let outcome = loop {
        tokio::select! {
            biased;
            sent = &mut body, if uploaded.is_none() => uploaded = Some(sent.is_ok()),
            outcome = &mut response => break outcome?,
        }
    };
    // The server answered before the request ended: the rest of it still goes up.
    let uploaded = match uploaded {
        Some(uploaded) => uploaded,
        None => body.await.is_ok(),
    };
    Some((outcome, uploaded))
}

/// Passes the response to the app as it arrives, and returns what it was.
async fn forward_response(
    respond: &mut Respond,
    head: Response<RecvStream>,
    early: bool,
    act: &Activity,
) -> Outcome {
    let (parts, mut body) = head.into_parts();
    let mut headers = parts.headers.clone();
    let names: Vec<_> = headers.keys().filter(|n| is_connection_header(n)).cloned().collect();
    for name in names {
        headers.remove(name);
    }
    let ended = body.is_end_stream();
    let status = parts.status.as_u16();
    let mut out = Response::new(());
    *out.status_mut() = parts.status;
    *out.headers_mut() = headers.clone();
    if ended && !early {
        let (body, trailers, last) = (Some(Vec::new()), HeaderMap::new(), Last::Head(out));
        return Outcome::Reply { status, headers, body, trailers, early, last };
    }
    let Ok(mut tx) = respond.send_response(out, ended) else {
        return Outcome::Cancelled;
    };
    let (mut copy, mut trailers, mut last) = (Some(Vec::new()), HeaderMap::new(), Last::Sent);
    if !ended {
        let passed = pass(&mut body, Some(&mut tx), &mut copy, act, true).await;
        let passed = passed.and_then(|rest| {
            if early { finish(&mut tx, rest.clone()).map(|()| rest) } else { Ok(rest) }
        });
        match passed {
            Ok(rest) => {
                trailers = rest;
                if !early {
                    last = Last::Trailers(tx, trailers.clone());
                }
            }
            Err(err) => {
                let cancelled = poll_fn(|cx| Poll::Ready(tx.poll_reset(cx).is_ready())).await;
                tx.send_reset(err.reason().unwrap_or(Reason::CANCEL));
                return if cancelled { Outcome::Cancelled } else { Outcome::Cut };
            }
        }
    }
    Outcome::Reply { status, headers, body: copy, trailers, early, last }
}

/// Passes one body from `rx` to `tx` as it arrives and returns its trailers. `copy` keeps the
/// body up to the frame limit and is `None` past it. With `cancel`, a reset of `tx` by its peer
/// ends the wait for more data, so that the sender of `rx` is reset and stops its work.
async fn pass(
    rx: &mut RecvStream,
    mut tx: Option<&mut SendStream<Bytes>>,
    copy: &mut Option<Vec<u8>>,
    act: &Activity,
    cancel: bool,
) -> Result<HeaderMap, h2::Error> {
    loop {
        let chunk = tokio::select! {
            chunk = next_data(rx, act) => chunk?,
            reason = async {
                match &mut tx {
                    Some(tx) if cancel => poll_fn(|cx| tx.poll_reset(cx)).await,
                    _ => std::future::pending().await,
                }
            } => return Err(reason?.into()),
        };
        let Some(chunk) = chunk else { break };
        *copy = copy.take().filter(|c| c.len() + chunk.len() <= MAX_FRAME_BYTES);
        if let Some(copy) = copy {
            copy.extend_from_slice(&chunk);
        }
        if let Some(tx) = &mut tx {
            push(tx, chunk, act).await?;
        }
    }
    Ok(rx.trailers().await?.unwrap_or_default())
}
