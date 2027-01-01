//! HTTP/2: h2c with prior knowledge (on the proxy port or inside `CONNECT`) and TLS that
//! negotiated `h2` by ALPN. Each stream is one call with the key of the same HTTP/1.1 call, so
//! gRPC is plain HTTP/2 here: binary bodies stay exact, and trailers (`grpc-status`) are
//! recorded and replayed. Record mode sends the app's streams on one upstream connection.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::{Reason, RecvStream, SendStream};
use http::header::{CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode, Uri};
use reproit_record::{Answer, Body, Call, Reply};

use crate::activity::{Activity, idle};
use crate::h2_record;
use crate::http::{Conn, Ctx, HttpMode, Target, split_host_port};
use crate::http_codec::clean_headers;
use crate::http_io::Prefixed;
use crate::{Io, MAX_FRAME_BYTES, Parsed, ProxyError, Replayed};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// Streams open at once on one app connection, and the largest header block of a stream.
const MAX_STREAMS: u32 = 128;
const MAX_HEADER_LIST: u32 = 64 * 1024;
/// The largest SETTINGS payload the first frame may have (the default frame size).
const MAX_FIRST_FRAME: usize = 16_384;

/// What the first bytes of a client connection are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Http1,
    Http2,
    /// The HTTP/2 preface with a first frame that is not a valid SETTINGS frame.
    Malformed,
}

/// Tells HTTP/2 from HTTP/1.1 by the first bytes and uses none of them. HTTP/2 is the preface
/// and a whole first frame, which must be a valid SETTINGS frame (RFC 9113, section 3.4).
///
/// # Errors
/// Never: a bad first frame is `Start::Malformed`, which record mode relays raw.
pub fn sniff_start(buf: &[u8]) -> Parsed<Start> {
    let seen = buf.len().min(PREFACE.len());
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[..seen] != PREFACE[..seen] {
        return Ok(Some((Start::Http1, 0)));
    }
    let Some(head) = buf.get(PREFACE.len()..PREFACE.len() + 9) else { return Ok(None) };
    let len = usize::from(head[0]) << 16 | usize::from(head[1]) << 8 | usize::from(head[2]);
    let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
    // Type 4 is SETTINGS. Flag 1 is ACK, which a first frame cannot carry.
    if head[3] != 4 || head[4] & 1 != 0 || stream != 0 || len % 6 != 0 || len > MAX_FIRST_FRAME {
        return Ok(Some((Start::Malformed, 0)));
    }
    let start = PREFACE.len() + 9;
    let Some(payload) = buf.get(start..start + len) else { return Ok(None) };
    let valid = payload.as_chunks::<6>().0.iter().all(|&[i0, i1, v0, v1, v2, v3]| {
        let value = u32::from_be_bytes([v0, v1, v2, v3]);
        match u16::from_be_bytes([i0, i1]) {
            2 => value <= 1,
            4 => value <= 0x7fff_ffff,
            5 => (16_384..=16_777_215).contains(&value),
            _ => true,
        }
    });
    Ok(Some((if valid { Start::Http2 } else { Start::Malformed }, 0)))
}

/// Serves one HTTP/2 client connection. `origin` is the tunnel's origin. On the proxy port it
/// is `None`, and the first stream's authority picks the upstream. `up` is an upstream TLS
/// connection that already negotiated `h2`.
pub(crate) async fn serve(
    ctx: &Ctx,
    mut conn: Conn,
    start: Start,
    origin: Option<&Target>,
    up: Option<Box<dyn Io>>,
) -> Result<(), ProxyError> {
    let record = ctx.proxy.mode == HttpMode::Record;
    if start == Start::Malformed || ctx.relay_only {
        // Fail open: record mode relays the bytes to the origin unchanged. Replay has no
        // upstream, and the proxy port has no origin to relay to, so the connection ends.
        return match (record, origin) {
            (true, Some(origin)) => h2_record::relay(ctx, &mut conn, origin, up).await,
            _ => Ok(()),
        };
    }
    let io = Prefixed::new(std::mem::take(&mut conn.buf), conn.io);
    let mut server = h2::server::Builder::new()
        .max_concurrent_streams(MAX_STREAMS)
        .max_header_list_size(MAX_HEADER_LIST)
        .handshake::<_, Bytes>(io)
        .await?;
    let tunnel = origin.is_some();
    let mut origin = origin.cloned();
    let pool = Arc::new(h2_record::Pool::new(up));
    let mut streams = tokio::task::JoinSet::new();
    loop {
        // An idle connection with no open stream ends, as an idle HTTP/1.1 one does.
        let next = if streams.is_empty() {
            let Ok(next) = tokio::time::timeout(idle(), server.accept()).await else { break };
            next
        } else {
            server.accept().await
        };
        let Some(next) = next else { break };
        let (req, mut respond) = next?;
        while streams.try_join_next().is_some() {}
        let Some(target) = stream_target(req.uri(), origin.as_ref(), tunnel) else {
            // An absolute URI is needed on the proxy port, and one connection has one origin.
            let _ = send_status(&mut respond, 421).await;
            continue;
        };
        if !record {
            streams.spawn(replay(ctx.clone(), target, req, respond));
            continue;
        }
        let origin = origin.get_or_insert_with(|| target.origin());
        let upstream = (Arc::clone(&pool), origin.clone());
        streams.spawn(h2_record::stream(ctx.clone(), upstream, target, req, respond));
    }
    // Streams still open finish while the connection closes, bounded by the idle time.
    let closed = std::future::poll_fn(|cx| server.poll_closed(cx));
    let _ = tokio::time::timeout(idle(), closed).await;
    Ok(())
}

/// Where a stream goes. In a tunnel, the tunnel's origin. On the proxy port, the stream's
/// scheme and authority, which must match the origin of the first stream.
fn stream_target(uri: &Uri, origin: Option<&Target>, tunnel: bool) -> Option<Target> {
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    if let (true, Some(origin)) = (tunnel, origin) {
        return Some(Target::new(origin.https, origin.host.clone(), origin.port, path));
    }
    let https = uri.scheme_str() == Some("https");
    let authority = uri.authority()?.as_str();
    let (host, port) = split_host_port(authority, if https { 443 } else { 80 }).ok()?;
    let target = Target::new(https, host, port, path);
    match origin {
        Some(o) if (o.https, &o.host, o.port) != (https, &target.host, port) => None,
        _ => Some(target),
    }
}

/// The call of a stream, with the `x-reproit-op` tag taken out of its headers.
pub(crate) fn call(
    parts: &http::request::Parts,
    target: &Target,
    body: &[u8],
) -> (Option<reproit_record::OpId>, Call) {
    let (tag, headers) = clean_headers(&to_pairs(&parts.headers));
    let method = parts.method.as_str().to_owned();
    let url = target.url.clone();
    (tag, Call::Http { method, url, headers, body: Body::from_bytes(body) })
}

/// Answers one stream from the capture. The proxy never opens a socket here.
async fn replay(ctx: Ctx, target: Target, req: http::Request<RecvStream>, mut respond: Respond) {
    let (parts, mut rx) = req.into_parts();
    let body = match read_all(&mut rx).await {
        Ok(Some(body)) => body,
        Ok(None) => return drop(send_status(&mut respond, 413).await),
        Err(_) => return,
    };
    let (tag, call) = call(&parts, &target, &body);
    ctx.stats.add_call();
    let reply = match ctx.hub.replay_tagged(tag.as_ref(), &call) {
        Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
            tokio::time::sleep(Duration::from_millis(fault.after_ms())).await;
            return respond.send_reset(Reason::REFUSED_STREAM);
        }
        Some(
            Replayed::Recorded(Reply::Http { status, headers, body, trailers })
            | Replayed::Answer(Answer::Http { status, headers, body, trailers }),
        ) => Some((status, headers, body, trailers)),
        _ => None,
    };
    let reply = reply.and_then(|(status, headers, body, trailers)| {
        let (head, trailers) = (to_map(&headers)?, to_map(&trailers)?);
        Some((StatusCode::from_u16(status).ok()?, head, body.to_bytes().ok()?, trailers))
    });
    let Some((status, headers, body, trailers)) = reply else {
        ctx.stats.add_divergent();
        let headers = to_map(&[("content-type".into(), "application/json".into())]);
        let (status, body) = (StatusCode::from_u16(599), crate::http::DIVERGED_BODY);
        let (Ok(status), Some(headers)) = (status, headers) else { return };
        let _ = send(&mut respond, status, headers, body.into(), HeaderMap::new()).await;
        return;
    };
    let _ = send(&mut respond, status, headers, body.into(), trailers).await;
}

pub(crate) type Respond = SendResponse<Bytes>;

/// Sends a whole response: the head, the body, and the trailers when there are any.
pub(crate) async fn send(
    respond: &mut Respond,
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    trailers: HeaderMap,
) -> Result<(), h2::Error> {
    let mut head = Response::new(());
    *head.status_mut() = status;
    *head.headers_mut() = headers;
    let end = body.is_empty() && trailers.is_empty();
    let mut tx = respond.send_response(head, end)?;
    if !end {
        push(&mut tx, body, &Activity::default()).await?;
        finish(&mut tx, trailers)?;
    }
    Ok(())
}

/// A bodiless response that the proxy makes itself.
pub(crate) async fn send_status(respond: &mut Respond, status: u16) -> Result<(), h2::Error> {
    let status =
        StatusCode::from_u16(status).map_err(|_| h2::Error::from(Reason::INTERNAL_ERROR))?;
    send(respond, status, HeaderMap::new(), Bytes::new(), HeaderMap::new()).await
}

/// Ends a stream: with its trailers, or with an empty last DATA frame.
pub(crate) fn finish(tx: &mut SendStream<Bytes>, trailers: HeaderMap) -> Result<(), h2::Error> {
    if trailers.is_empty() { tx.send_data(Bytes::new(), true) } else { tx.send_trailers(trailers) }
}

/// Sends `data` as the peer's flow control allows, so a slow reader holds back the sender and
/// no buffer grows past a window. `act` is the idle clock of the stream.
pub(crate) async fn push(
    tx: &mut SendStream<Bytes>,
    mut data: Bytes,
    act: &Activity,
) -> Result<(), h2::Error> {
    while !data.is_empty() {
        tx.reserve_capacity(data.len());
        let granted = act
            .watch(std::future::poll_fn(|cx| tx.poll_capacity(cx)))
            .await
            .ok_or_else(|| h2::Error::from(Reason::CANCEL))?
            .ok_or_else(|| h2::Error::from(Reason::CANCEL))??;
        if granted > 0 {
            tx.send_data(data.split_to(granted.min(data.len())), false)?;
        }
    }
    Ok(())
}

/// The next DATA of a stream. `None` is the end of the body. `act` is the idle clock of the
/// stream, which both directions share: a side may be quiet while the other one sends.
pub(crate) async fn next_data(
    rx: &mut RecvStream,
    act: &Activity,
) -> Result<Option<Bytes>, h2::Error> {
    let Some(next) = act.watch(rx.data()).await else {
        return Err(Reason::CANCEL.into());
    };
    let Some(chunk) = next else { return Ok(None) };
    let chunk = chunk?;
    rx.flow_control().release_capacity(chunk.len())?;
    Ok(Some(chunk))
}

/// Reads a whole request body. `None` when it is over the frame limit.
async fn read_all(rx: &mut RecvStream) -> Result<Option<Vec<u8>>, h2::Error> {
    let (mut body, act) = (Vec::new(), Activity::default());
    while let Some(chunk) = next_data(rx, &act).await? {
        if body.len() + chunk.len() > MAX_FRAME_BYTES {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// Headers as text pairs. HTTP/2 names are lowercase. A value that is not UTF-8 is kept lossy,
/// since headers never enter a call key.
pub(crate) fn to_pairs(map: &HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .map(|(n, v)| (n.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect()
}

/// Recorded headers as an HTTP/2 header map, without the headers HTTP/2 forbids and without
/// `content-length`, which redaction can make wrong. `None` when a name or value is invalid.
pub(crate) fn to_map(pairs: &[(String, String)]) -> Option<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        if is_connection_header(&name) || name == CONTENT_LENGTH {
            continue;
        }
        map.append(name, HeaderValue::from_bytes(value.as_bytes()).ok()?);
    }
    Some(map)
}

/// Connection-specific headers, which an HTTP/2 message must not carry (RFC 9113, 8.2.2).
pub(crate) fn is_connection_header(name: &HeaderName) -> bool {
    [CONNECTION, TRANSFER_ENCODING, UPGRADE].contains(name)
        || ["keep-alive", "proxy-connection"].contains(&name.as_str())
}

impl From<h2::Error> for ProxyError {
    fn from(err: h2::Error) -> Self {
        Self::Io(std::io::Error::other(err))
    }
}
