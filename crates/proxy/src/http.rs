//! The HTTP/1.1 forward proxy that apps reach through `HTTP_PROXY`. Each client connection runs
//! a keep-alive loop of requests. `CONNECT` with a CA terminates TLS with a leaf for the host
//! and runs the same loop inside the tunnel, so HTTPS calls are recorded and replayed too. A
//! connection that starts with the HTTP/2 preface goes to `h2`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use reproit_record::{Answer, Body, Call, OpId, Reply};
use rustls::AlertDescription;
use rustls::server::Acceptor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;

use crate::activity::{Activity, Read};
use crate::h2::{Start, sniff_start};
use crate::http_codec::{
    BodyKind, RequestHead, clean_headers, decode_chunked, encode_response, header, header_has,
    is_bodiless, request_body_kind,
};
use crate::http_hop::{Route, hop};
use crate::http_io::{ClientSocket, Prefixed};
use crate::http_raw::{Lenient, any_request_head};
use crate::pump::read_frame;
use crate::{
    Ca, HttpUpstreamTls, Hub, Io, Parsed, ProxyError, Replayed, Stats, WireProxy, check_size, h2,
    h2_record, http_record,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMode {
    Record,
    Replay,
}

pub struct HttpProxy {
    pub mode: HttpMode,
    /// The interception CA. Without it, `CONNECT` is a blind tunnel in record mode and refused
    /// in replay mode.
    pub ca: Option<Arc<Ca>>,
    /// Replay of a trace: calls to these services go live to their local replay apps.
    pub routes: Arc<[Route]>,
    /// Extra trusted CAs for HTTPS upstreams in record mode, from `[proxy] upstream_ca`.
    pub upstream_tls: Option<Arc<HttpUpstreamTls>>,
}

pub(crate) const DIVERGED_BODY: &[u8] = br#"{"reproit":"diverged"}"#;
const DIVERGED_STATUS: u16 = 599;

impl WireProxy for HttpProxy {
    // Above the outbound calls one app has in flight, and a hung storm holds about 1,000 sockets.
    const MAX_CONNECTIONS: usize = 512;
    // Connections over the cap are relayed raw. A storm of app calls cannot exceed this many.
    const MAX_OVERFLOW: usize = 4096;

    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        Ctx { proxy: self, hub, stats, relay_only: false, reset: Arc::default() }.run(client).await
    }

    async fn overflow(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        // Replay has no upstream to relay to, so it keeps closing the connection.
        if self.mode == HttpMode::Replay {
            return Ok(());
        }
        Ctx { proxy: self, hub, stats, relay_only: true, reset: Arc::default() }.run(client).await
    }
}

/// One client connection.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) proxy: Arc<HttpProxy>,
    pub(crate) hub: Arc<dyn Hub>,
    pub(crate) stats: Arc<Stats>,
    /// The connection is over the cap: relay its bytes and record nothing.
    pub(crate) relay_only: bool,
    /// Set to close the client connection with a reset, see [`ClientSocket`].
    pub(crate) reset: Arc<AtomicBool>,
}

impl Ctx {
    async fn run(&self, client: TcpStream) -> std::io::Result<()> {
        let client = ClientSocket::new(client, Arc::clone(&self.reset));
        match serve_conn(self, Conn::new(Box::new(client)), None, None).await {
            Err(ProxyError::Io(err)) => Err(err),
            // A request the proxy cannot follow ends only its own connection.
            _ => Ok(()),
        }
    }
}

/// A stream and the bytes read from it that no frame has used yet.
pub(crate) struct Conn {
    pub(crate) io: Box<dyn Io>,
    pub(crate) buf: Vec<u8>,
}

impl Conn {
    pub(crate) fn new(io: Box<dyn Io>) -> Self {
        Self { io, buf: Vec::new() }
    }

    /// Reads a head. Returns it with its raw bytes, which a fail-open relay sends unchanged.
    pub(crate) async fn head<T>(
        &mut self,
        parse: fn(&[u8]) -> Parsed<T>,
    ) -> Result<Option<(T, Vec<u8>)>, ProxyError> {
        let with_raw =
            |buf: &[u8]| Ok(parse(buf)?.map(|(head, used)| ((head, buf[..used].to_vec()), used)));
        read_frame(&mut self.io, &mut self.buf, with_raw).await
    }

    /// Reads a whole body. On error the unused bytes stay in `buf` for a fail-open relay.
    pub(crate) async fn body(&mut self, kind: BodyKind) -> Result<Vec<u8>, ProxyError> {
        let ended = ProxyError::Malformed("body ended early");
        match kind {
            BodyKind::Empty => Ok(Vec::new()),
            BodyKind::Length(len) => {
                let exact = |buf: &[u8]| Ok((buf.len() >= len).then(|| (buf[..len].to_vec(), len)));
                read_frame(&mut self.io, &mut self.buf, exact).await?.ok_or(ended)
            }
            BodyKind::Chunked => {
                read_frame(&mut self.io, &mut self.buf, decode_chunked).await?.ok_or(ended)
            }
            BodyKind::UntilClose => {
                // Only the real end of the stream completes the body, not the idle time.
                loop {
                    match Activity::default().read(&mut self.io, &mut self.buf).await? {
                        Read::Data => check_size(self.buf.len())?,
                        Read::End => return Ok(std::mem::take(&mut self.buf)),
                        Read::Idle => return Err(ended),
                    }
                }
            }
        }
    }

    pub(crate) async fn write_status(&mut self, status: u16) -> Result<(), ProxyError> {
        let bytes = encode_response(status, &[], b"", false);
        Ok(self.io.write_all(&bytes).await?)
    }
}

/// Where a request goes. `url` is the absolute URL without a default port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) https: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) path: String,
    pub(crate) url: String,
}

impl Target {
    pub(crate) fn new(https: bool, host: String, port: u16, path: &str) -> Self {
        let scheme = if https { "https" } else { "http" };
        let default = if https { 443 } else { 80 };
        let shown = if host.contains(':') { format!("[{host}]") } else { host.clone() };
        let port_part = if port == default { String::new() } else { format!(":{port}") };
        let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
        Self { url: format!("{scheme}://{shown}{port_part}{path}"), https, host, port, path }
    }

    /// The same scheme, host, and port with the path `/`.
    pub(crate) fn origin(&self) -> Self {
        Self::new(self.https, self.host.clone(), self.port, "/")
    }

    /// `host:port` for a socket connect.
    pub(crate) fn addr(&self) -> String {
        let host =
            if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{host}:{}", self.port)
    }

    /// Resolves an absolute-form target, or an origin-form one inside an intercepted tunnel
    /// (`tls`) or with a Host header.
    fn resolve(head: &RequestHead, tls: Option<&Target>) -> Result<Self, ProxyError> {
        let target = head.target.as_str();
        let lower = target.get(..8).unwrap_or(target).to_ascii_lowercase();
        let (https, rest) = if lower.starts_with("http://") {
            (false, &target[7..])
        } else if lower.starts_with("https://") {
            (true, &target[8..])
        } else if target.starts_with('/') {
            if let Some(origin) = tls {
                return Ok(Self::new(origin.https, origin.host.clone(), origin.port, target));
            }
            let host = header(&head.headers, "host").ok_or(ProxyError::Malformed("host"))?;
            let (host, port) = split_host_port(host, 80)?;
            return Ok(Self::new(false, host, port, target));
        } else {
            return Err(ProxyError::Malformed("request target"));
        };
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(split);
        let (host, port) = split_host_port(authority, if https { 443 } else { 80 })?;
        Ok(Self::new(https, host, port, path))
    }
}

/// Splits `host[:port]` or `[v6][:port]`, dropping any user info.
pub(crate) fn split_host_port(
    authority: &str,
    default_port: u16,
) -> Result<(String, u16), ProxyError> {
    let bad = ProxyError::Malformed("authority");
    let authority = authority.rsplit('@').next().unwrap_or_default();
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or(bad)?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(text) => text.parse().map_err(|_| ProxyError::Malformed("port"))?,
        None => default_port,
    };
    if host.is_empty() {
        return Err(ProxyError::Malformed("host"));
    }
    Ok((host.to_ascii_lowercase(), port))
}

/// The keep-alive loop of one client connection, or its HTTP/2 session. `tls` is the origin of
/// an intercepted tunnel, and `up` an upstream that negotiated `h2` for it.
fn serve_conn<'a>(
    ctx: &'a Ctx,
    mut conn: Conn,
    tls: Option<&'a Target>,
    up: Option<Box<dyn Io>>,
) -> Pin<Box<dyn Future<Output = Result<(), ProxyError>> + Send + 'a>> {
    // Boxed because CONNECT handling calls back into this loop for the tunnel.
    Box::pin(async move {
        match read_frame(&mut conn.io, &mut conn.buf, sniff_start).await? {
            None => return Ok(()),
            Some(Start::Http1) => {}
            Some(start) => return h2::serve(ctx, conn, start, tls, up).await,
        }
        loop {
            let (head, raw) = match conn.head(any_request_head).await {
                Ok(Some(next)) => next,
                Ok(None) => return Ok(()),
                Err(ProxyError::TooLarge { .. }) => return conn.write_status(431).await,
                Err(err) => return Err(err),
            };
            let (parsed, _) = &head;
            if parsed.method.eq_ignore_ascii_case("CONNECT") && tls.is_none() {
                return connect(ctx, conn, &parsed.target).await;
            }
            let Ok(target) = Target::resolve(parsed, tls) else {
                return conn.write_status(400).await;
            };
            if !request(ctx, &mut conn, &head, raw, &target).await? {
                return Ok(());
            }
        }
    })
}

/// Handles one request. Returns false when the connection must end.
async fn request(
    ctx: &Ctx,
    conn: &mut Conn,
    (head, refused): &Lenient<RequestHead>,
    raw: Vec<u8>,
    target: &Target,
) -> Result<bool, ProxyError> {
    let upgrade = header(&head.headers, "upgrade").is_some();
    if ctx.relay_only || upgrade {
        // An upgrade switches the protocol, so its connection stays with this upstream.
        let raw = if upgrade { raw } else { closing(&raw) };
        return unrecordable(ctx, conn, (&raw, head), target, 502).await;
    }
    if header_has(&head.headers, "expect", "100-continue") {
        conn.io.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let body = match request_body_kind(&head.headers) {
        Ok(kind) => conn.body(kind).await,
        Err(err) => Err(err),
    };
    let body = match body {
        Ok(body) => body,
        Err(ProxyError::Io(err)) => return Err(err.into()),
        Err(_) => return unrecordable(ctx, conn, (&closing(&raw), head), target, 413).await,
    };
    let close = header_has(&head.headers, "connection", "close")
        || header_has(&head.headers, "proxy-connection", "close")
        || (head.version == 0 && !header_has(&head.headers, "connection", "keep-alive"));
    let (tag, headers) = clean_headers(&head.headers);
    let live = ctx.proxy.routes.iter().find(|r| r.host == target.host && r.port == target.port);
    let method = head.method.as_str();
    if let (HttpMode::Replay, Some(route)) = (ctx.proxy.mode, live) {
        hop(ctx, conn, route, (method, target, headers, body), tag.as_ref()).await?;
        return Ok(false);
    }
    let keep = match ctx.proxy.mode {
        HttpMode::Record => {
            // The bytes of a head that the parser refused go on as they are.
            let raw = refused.then_some((raw.as_slice(), head.headers.as_slice()));
            let client = (tag.as_ref(), head.version == 0);
            http_record::exchange(ctx, conn, target, (method, headers, body, raw), client).await?
        }
        HttpMode::Replay => {
            let (url, body) = (target.url.clone(), Body::from_bytes(&body));
            let call = Call::Http { method: method.to_owned(), url, headers, body };
            replay(ctx, conn, method, (tag.as_ref(), &call)).await?
        }
    };
    Ok(keep && !close)
}

/// A request the proxy cannot record. Record mode relays it raw (fail open). Replay never opens
/// a socket, so it answers `status`.
async fn unrecordable(
    ctx: &Ctx,
    conn: &mut Conn,
    (raw, head): (&[u8], &RequestHead),
    target: &Target,
    status: u16,
) -> Result<bool, ProxyError> {
    match ctx.proxy.mode {
        HttpMode::Record => {
            let tag = clean_headers(&head.headers).0;
            http_record::tunnel(ctx, conn, target, Some((raw, tag.as_ref()))).await?;
        }
        HttpMode::Replay => conn.write_status(status).await?,
    }
    Ok(false)
}

/// `raw_head` with `connection: close` added, so that a request relayed raw is the last on its
/// connection. A keep-alive client then sends its next request, maybe for another host, on a
/// new connection that the proxy routes again, not into this relay.
fn closing(raw_head: &[u8]) -> Vec<u8> {
    // The head ends with an empty line: CRLF, or a bare LF, which the parser also accepts.
    let blank = 1 + usize::from(raw_head.ends_with(b"\r\n"));
    let (fields, blank) = raw_head.split_at(raw_head.len() - blank);
    [fields, b"connection: close\r\n", blank].concat()
}

/// Replies to one request. Returns false when an injected fault ended the connection.
async fn replay(
    ctx: &Ctx,
    conn: &mut Conn,
    method: &str,
    (tag, call): (Option<&OpId>, &Call),
) -> Result<bool, ProxyError> {
    ctx.stats.add_call();
    let reply = match ctx.hub.replay_tagged(tag, call) {
        Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
            tokio::time::sleep(std::time::Duration::from_millis(fault.after_ms())).await;
            return Ok(false);
        }
        Some(
            Replayed::Recorded(Reply::Http { status, headers, body, .. })
            | Replayed::Answer(Answer::Http { status, headers, body, .. }),
        ) => body.to_bytes().ok().map(|body| (status, headers, body)),
        _ => None,
    };
    let (status, headers, body) = reply.unwrap_or_else(|| {
        ctx.stats.add_divergent();
        let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        (DIVERGED_STATUS, headers, DIVERGED_BODY.to_vec())
    });
    let bytes = encode_response(status, &headers, &body, is_bodiless(method, status));
    conn.io.write_all(&bytes).await?;
    Ok(true)
}

/// The first byte of a TLS handshake record.
const TLS_HANDSHAKE: u8 = 0x16;

/// True when the client ended the handshake with an alert about the certificate. A client that only
/// closes the connection can have another reason, such as a timeout. `DecryptError` is the alert of
/// an app that trusts an older CA of the project, which has the same name and another key.
fn rejects_certificate(err: &std::io::Error) -> bool {
    let inner = err.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>());
    matches!(
        inner,
        Some(rustls::Error::AlertReceived(
            AlertDescription::BadCertificate
                | AlertDescription::CertificateUnknown
                | AlertDescription::UnknownCA
                | AlertDescription::DecryptError
        ))
    )
}

/// `CONNECT host:port`: intercept with the CA, else tunnel blind (record) or refuse (replay).
/// Inside an intercepted tunnel, plain HTTP is served too: Node 24's `fetch` sends `http://`
/// URLs through `CONNECT` when it uses the `HTTP_PROXY` variables.
async fn connect(ctx: &Ctx, mut conn: Conn, authority: &str) -> Result<(), ProxyError> {
    let Ok((host, port)) = split_host_port(authority, 443) else {
        return conn.write_status(400).await;
    };
    let origin = Target::new(true, host, port, "/");
    match (&ctx.proxy.ca, ctx.proxy.mode) {
        (_, HttpMode::Record) if ctx.relay_only => {
            http_record::tunnel(ctx, &mut conn, &origin, None).await
        }
        // A client sends nothing before the 200, so leftover bytes mean a protocol error.
        (Some(ca), _) if conn.buf.is_empty() => {
            conn.io.write_all(http_record::CONNECT_ESTABLISHED).await?;
            let mut first = Vec::with_capacity(1);
            if Activity::default().read(&mut (&mut conn.io).take(1), &mut first).await?
                != Read::Data
            {
                return Ok(());
            }
            if first[0] != TLS_HANDSHAKE {
                conn.buf.push(first[0]);
                let plain = Target::new(false, origin.host, origin.port, "/");
                return serve_conn(ctx, conn, Some(&plain), None).await;
            }
            let io = Prefixed::new(first, conn.io);
            let start = LazyConfigAcceptor::new(Acceptor::default(), io).await?;
            let alpn = start.client_hello().alpn();
            let offers_h2 = alpn.is_some_and(|mut names| names.any(|name| name == b"h2"));
            // Record mode offers `h2` only when the origin speaks it, so an HTTP/1.1 origin
            // still gets HTTP/1.1 requests. Its connection then carries the app's streams.
            let up = if offers_h2 && ctx.proxy.mode == HttpMode::Record {
                h2_record::connect(ctx, &origin).await.ok()
            } else {
                None
            };
            // A trace hop goes live over HTTP/1.1 only, so its origin is never offered `h2`.
            let hop =
                ctx.proxy.routes.iter().any(|r| r.host == origin.host && r.port == origin.port);
            let replay = ctx.proxy.mode == HttpMode::Replay && !hop;
            let h2 = offers_h2 && (replay || up.is_some());
            let accepted = start.into_stream(ca.server_config(&origin.host, h2)?).await;
            let tls = accepted.inspect_err(|err| {
                if rejects_certificate(err) {
                    ctx.stats.warn_rejected_ca(&origin.host);
                }
            })?;
            serve_conn(ctx, Conn::new(Box::new(tls)), Some(&origin), up).await
        }
        (Some(_), _) => conn.write_status(400).await,
        (None, HttpMode::Record) => http_record::tunnel(ctx, &mut conn, &origin, None).await,
        (None, HttpMode::Replay) => conn.write_status(502).await,
    }
}
