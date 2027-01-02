use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use axum_core::BoxError;
use axum_core::body::Body;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures::FutureExt as _;
use http::{Request, Response, StatusCode};
use http_body::Body as HttpBody;
use serde_json::{Value, json};
use tower_layer::Layer;
use tower_service::Service;

use crate::breaker::Permit;
use crate::client::{Client, NoReply, skip_frame};
use crate::op::{Mode, OP, Op, Ticks, new_id, valid_id};
use crate::request_body::{Patience, read_ahead};
use crate::response_body;
use crate::{OP_HEADER, PARENT_HEADER, TRACE_HEADER};

/// Record never waits long for the engine. Replay waits, and its cap only ends a hung engine.
const RECORD_SECS: u64 = 2;
const REPLAY_SECS: u64 = 3600;
/// The capture limit. A larger body runs as an op with no capture.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;

/// What the app or the job gets when the engine has nothing to replay.
pub(crate) const NO_REPLAY_DATA: &str =
    "replay has no recorded data for this request. Run it with \"reproit <id>\".";

/// A server drops the future of a request when its client goes away. That is no failure of the app.
const CLIENT_GONE: Dropped = (499, Value::Null);

thread_local! {
    static PANIC: Cell<Option<Value>> = const { Cell::new(None) };
}

/// Inbound layer. It does nothing when `REPROIT_CONTROL` is unset.
#[derive(Clone)]
pub struct ReproitLayer {
    pub(crate) active: Option<Arc<Client>>,
}

impl ReproitLayer {
    #[must_use]
    pub fn from_env() -> Self {
        let replay = std::env::var("REPROIT_MODE").is_ok_and(|m| m == "replay");
        let mode = if replay { Mode::Replay } else { Mode::Record };
        let addr = std::env::var("REPROIT_CONTROL").ok().filter(|a| !a.is_empty());
        addr.map_or(Self { active: None }, |a| Self::new(a, mode))
    }

    #[must_use]
    pub fn new(addr: impl Into<String>, mode: Mode) -> Self {
        // The hook runs on the thread that catches the panic, so a thread-local can carry it.
        static HOOK: Once = Once::new();
        HOOK.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let site = info.location().map(|l| format!("{}:{}", l.file(), l.line()));
                // Cargo gives workspace crates relative paths, registry crates and std absolute
                // ones. Rust has no exception type name, so every panic is "panic".
                // A frame names the same site on every OS, so Windows separators become '/'.
                let frame = site
                    .filter(|s| !Path::new(s).is_absolute())
                    .map(|s| s.replace(std::path::MAIN_SEPARATOR, "/"));
                let message = info.payload_as_str().unwrap_or_default();
                PANIC.set(Some(json!({"kind": "panic", "message": message, "frame": frame})));
                prev(info);
            }));
        });
        Self { active: Some(Arc::new(Client::new(addr.into(), mode))) }
    }
}

impl<S> Layer<S> for ReproitLayer {
    type Service = ReproitService<S>;

    fn layer(&self, inner: S) -> ReproitService<S> {
        ReproitService { inner, active: self.active.clone() }
    }
}

#[derive(Clone)]
pub struct ReproitService<S> {
    inner: S,
    active: Option<Arc<Client>>,
}

/// Like an axum route, it takes any body and gives the inner service an axum [`Body`]. An axum
/// [`Body`] stays the same object when the layer has nothing to do with it.
impl<S, B, R> Service<Request<B>> for ReproitService<S>
where
    S: Service<Request<Body>, Response = Response<R>> + Clone + Send + 'static,
    S::Future: Send,
    S::Error: Send,
    B: HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
    R: HttpBody<Data = Bytes> + Send + 'static,
    R::Error: Into<BoxError>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        // Use the instance that poll_ready prepared and leave a fresh clone behind.
        let ready = self.inner.clone();
        let inner = std::mem::replace(&mut self.inner, ready);
        Box::pin(handle(self.active.clone(), inner, req.map(Body::new)))
    }
}

/// The status and the error of an op whose future the app dropped.
pub(crate) type Dropped = (u16, Value);

/// An op that the engine has in flight. [`Open::finish`] ends it. When the app drops the future of
/// the op instead (a timeout, an aborted task, a client that went away), the drop ends it, because
/// the engine would keep it in flight for good and give it the calls of other ops.
pub(crate) struct Open {
    client: Arc<Client>,
    pub op: Arc<Op>,
    pub dropped: Option<Dropped>,
}

impl Drop for Open {
    fn drop(&mut self) {
        if let Some((status, error)) = self.dropped.take() {
            self.client.end_later(end_frame(&self.op, status, &error, None));
        }
    }
}

/// Sends `start`, a `start` or `skip` frame, and makes the op from the reply. `None` when the
/// engine gave no usable reply. When the handler need not wait, the reply is `null`: the op then
/// copies no response.
pub(crate) async fn begin(
    client: &Arc<Client>,
    permit: Permit<'_>,
    (id, trace, parent): (String, String, Option<String>),
    mut start: Value,
    dropped: Option<Dropped>,
) -> Option<(Open, Value)> {
    let mode = client.mode;
    let wait = Duration::from_secs(if mode == Mode::Replay { REPLAY_SECS } else { RECORD_SECS });
    start["op"] = id.clone().into();
    if start["t"] == "start" {
        start["trace"] = trace.clone().into();
        if let Some(parent) = parent {
            start["parent"] = parent.into();
        }
    }
    // Before the wait: the app can drop the op while the engine already has the `start`.
    let op = Arc::new(Op::new(id.clone(), trace.clone(), None));
    let mut open = Open { client: client.clone(), op, dropped };
    let reply = client.start(start, wait).await;
    let hung = matches!(reply, Err(NoReply::Hung { .. }));
    permit.settle(hung && mode == Mode::Record);
    if matches!(reply, Err(NoReply::Hung { sent: true })) && mode == Mode::Record {
        // The engine can still read the `start` later. Without an `end`, the op would stay open
        // there and make later calls ambiguous. The drop of `open` sends it.
        open.dropped = Some(CLIENT_GONE);
        return None;
    }
    let reply = match reply {
        Ok(Some(reply)) => Some(reply),
        Ok(None) => return Some((open, Value::Null)),
        Err(_) => None,
    };
    let ticks = reply.as_ref().and_then(|reply| match (mode, reply["t"].as_str()) {
        (Mode::Record, Some("ok")) => Some(None),
        (Mode::Replay, Some("ticks")) => {
            serde_json::from_value::<Ticks>(reply["ticks"].clone()).ok().map(Some)
        }
        _ => None,
    });
    let (Some(reply), Some(ticks)) = (reply, ticks) else {
        open.dropped = None;
        return None;
    };
    if ticks.is_some() {
        open.op = Arc::new(Op::new(id, trace, ticks));
    }
    Some((open, reply))
}

/// The identity of the panic that this thread just caught. It stays in place, because a job
/// resumes its panic without the hook, and an outer op must report the same one.
pub(crate) fn panic_identity() -> Value {
    let identity = PANIC.take();
    PANIC.set(identity.clone());
    identity.unwrap_or_default()
}

/// The identity of the last panic of this thread, around code of the app whose panic is caught.
pub(crate) fn take_panic() -> Option<Value> {
    PANIC.take()
}

pub(crate) fn put_panic(identity: Option<Value>) {
    PANIC.set(identity);
}

/// Replay reads nothing new, so its seen ticks are empty, as the protocol wants.
fn end_frame(op: &Op, status: u16, error: &Value, response: Option<Value>) -> Value {
    let outcome = json!({"status": status, "error": error});
    let mut end = json!({"t": "end", "op": op.id, "outcome": outcome, "ticks": op.state().seen});
    if let Some(reason) = op.state().reason.clone() {
        end["outcome"]["capture_reason"] = reason.into();
    }
    if let Some(why) = op.state().unrecorded.clone() {
        end["outcome"]["unrecorded"] = why.into();
    }
    if let Some(response) = response {
        end["outcome"]["response"] = response;
    }
    end
}

impl Open {
    /// Sends `end`. With `ack`, it waits for the reply and returns false when the engine gave none.
    pub async fn finish(
        mut self,
        (status, error, response): (u16, Value, Option<Value>),
        ack: bool,
    ) -> bool {
        self.dropped = None;
        let end = end_frame(&self.op, status, &error, response);
        if ack {
            let reply = self.client.request(end, Duration::from_secs(REPLAY_SECS)).await;
            return reply.is_ok_and(|r| r["t"] == "ok");
        }
        self.client.end(end, Duration::from_secs(RECORD_SECS)).await;
        true
    }
}

fn plain(status: StatusCode, msg: &str) -> Response<Body> {
    let mut resp = Response::new(Body::from(msg.to_owned()));
    *resp.status_mut() = status;
    resp
}

pub(crate) fn body_json(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({"text": text}),
        Err(_) => json!({"b64": STANDARD.encode(bytes)}),
    }
}

/// The `start` frame of a request, or its `skip` frame with the reason why it has no whole body.
fn start_frame(parts: &http::request::Parts, body: &Result<Vec<u8>, &str>) -> Value {
    let target = parts.uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str);
    let body = match body {
        Ok(bytes) => body_json(bytes),
        Err(reason) => return skip_frame(target, reason),
    };
    let headers = parts
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned()));
    json!({"t": "start", "req": {
        "method": parts.method.as_str(), "target": target,
        "headers": headers.collect::<Vec<_>>(), "body": body,
    }})
}

async fn handle<S, R>(
    active: Option<Arc<Client>>,
    mut inner: S,
    req: Request<Body>,
) -> Result<Response<Body>, S::Error>
where
    S: Service<Request<Body>, Response = Response<R>>,
    R: HttpBody<Data = Bytes> + Send + 'static,
    R::Error: Into<BoxError>,
{
    let admitted = active.as_ref().and_then(|client| Some((client, client.admit()?)));
    let Some((client, permit)) = admitted else {
        return Ok(inner.call(req).await?.map(Body::new));
    };
    let mode = client.mode;
    let (parts, body) = req.into_parts();
    let patience = if mode == Mode::Replay { Patience::REPLAY } else { Patience::RECORD };
    let (body, bytes) = read_ahead(body, patience).await;
    let header = |name| parts.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let op_id = match mode {
        Mode::Replay => header(OP_HEADER),
        Mode::Record => new_id(16),
    };
    let trace = header(TRACE_HEADER).filter(|t| valid_id(t)).or_else(|| new_id(32));
    let parent = header(PARENT_HEADER).filter(|p| valid_id(p));
    // In replay, a request with no whole body is not the recorded one.
    let runs = mode == Mode::Record || bytes.is_ok();
    let start = start_frame(&parts, &bytes);
    drop(bytes);
    let head = parts.method == http::Method::HEAD;
    let req = Request::from_parts(parts, body);
    let (Some(op_id), Some(trace)) = (op_id.filter(|_| runs), trace) else {
        return Ok(inner.call(req).await?.map(Body::new));
    };
    // A replay that gives up on a request reports that it got no answer, so it wants no `end`.
    let dropped = (mode == Mode::Record).then_some(CLIENT_GONE);
    let started = begin(client, permit, (op_id, trace, parent), start, dropped).await;
    let Some((open, reply)) = started else {
        return match mode {
            Mode::Replay => {
                let text = format!("reproit: {NO_REPLAY_DATA}");
                Ok(plain(StatusCode::INTERNAL_SERVER_ERROR, &text))
            }
            Mode::Record => Ok(inner.call(req).await?.map(Body::new)),
        };
    };
    let guarded = AssertUnwindSafe(async { inner.call(req).await }).catch_unwind();
    let (status, error, out) = match OP.scope(open.op.clone(), guarded).await {
        Ok(Ok(resp)) => {
            let resp = resp.map(Body::new);
            // Replay always captures. Record captures only when the engine asked for this op.
            if mode == Mode::Replay || reply["capture_response"] == true {
                return Ok(response_body::tap(open, resp, head).await);
            }
            (resp.status().as_u16(), Value::Null, Ok(resp))
        }
        Ok(Err(err)) => (500, Value::Null, Err(err)),
        Err(_) => {
            let resp = plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
            (500, PANIC.take().unwrap_or(Value::Null), Ok(resp))
        }
    };
    open.finish((status, error, None), false).await;
    out
}

/// Tower layer for outbound HTTP clients. It adds [`crate::outbound_headers`] inside an op.
#[derive(Clone, Copy, Default)]
pub struct OutboundLayer;

impl<S> Layer<S> for OutboundLayer {
    type Service = OutboundService<S>;

    fn layer(&self, inner: S) -> OutboundService<S> {
        OutboundService(inner)
    }
}

#[derive(Clone)]
pub struct OutboundService<S>(S);

impl<S: Service<Request<B>>, B> Service<Request<B>> for OutboundService<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> S::Future {
        for (name, id) in crate::outbound_headers(req.uri()) {
            if let Ok(value) = http::HeaderValue::from_str(&id) {
                req.headers_mut().insert(name, value);
            }
        }
        self.0.call(req)
    }
}
