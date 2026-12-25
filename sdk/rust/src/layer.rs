use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures::FutureExt as _;
use http::{Request, Response, StatusCode};
use http_body::Body;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower_layer::Layer;
use tower_service::Service;

use crate::client::{Client, TOO_LARGE, skip_frame};
use crate::op::{Mode, OP, Op, Ticks, new_id, valid_id};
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
    pub(crate) active: Option<(Arc<Client>, Mode)>,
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
        Self { active: Some((Arc::new(Client { addr: addr.into(), ..Client::default() }), mode)) }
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
    active: Option<(Arc<Client>, Mode)>,
}

impl<S, B, R> Service<Request<B>> for ReproitService<S>
where
    S: Service<Request<B>, Response = Response<R>> + Clone + Send + 'static,
    S::Future: Send,
    S::Error: Send,
    B: Body + From<Bytes> + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    R: Body + From<Bytes> + From<String> + Send + 'static,
    R::Data: Send,
    R::Error: Send,
{
    type Response = Response<R>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<R>, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        // Use the instance that poll_ready prepared and leave a fresh clone behind.
        let ready = self.inner.clone();
        let inner = std::mem::replace(&mut self.inner, ready);
        Box::pin(handle(self.active.clone(), inner, req))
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
    dropped: Option<Dropped>,
}

impl Drop for Open {
    fn drop(&mut self) {
        // Without a runtime the process is about to end, which closes the connection.
        if let Some((status, error)) = self.dropped.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (client, end) = (self.client.clone(), end_frame(&self.op, status, &error, None));
            runtime.spawn(async move {
                client.notify(end, Duration::from_secs(RECORD_SECS)).await;
            });
        }
    }
}

/// Sends `start`, a `start` or `skip` frame, and makes the op from the reply. `None` when the engine gave no usable reply.
pub(crate) async fn begin(
    client: &Arc<Client>,
    mode: Mode,
    (id, trace, parent): (String, String, Option<String>),
    mut start: Value,
    dropped: Option<Dropped>,
) -> Option<(Open, Value)> {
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
    let reply = client.request(start, wait).await;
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

/// Replay reads nothing new, so its seen ticks are empty, as the protocol wants.
fn end_frame(op: &Op, status: u16, error: &Value, response: Option<Value>) -> Value {
    let outcome = json!({"status": status, "error": error});
    let mut end = json!({"t": "end", "op": op.id, "outcome": outcome, "ticks": op.state().seen});
    if let Some(reason) = op.state().reason.clone() {
        end["outcome"]["capture_reason"] = reason.into();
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
            return reply.is_some_and(|r| r["t"] == "ok");
        }
        self.client.notify(end, Duration::from_secs(RECORD_SECS)).await;
        true
    }
}

fn plain<R: From<String>>(status: StatusCode, msg: &str) -> Response<R> {
    let mut resp = Response::new(R::from(msg.to_owned()));
    *resp.status_mut() = status;
    resp
}

fn body_json(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({"text": text}),
        Err(_) => json!({"b64": STANDARD.encode(bytes)}),
    }
}

/// Reads the response body whole so the engine can have a copy, and gives the app's response
/// back unchanged. The copy is `None` when the body is over the cap: never a cut-off body.
/// The body is read only here, so a response that nobody asked for is never buffered.
async fn buffer_response<R>(resp: Response<R>) -> (Response<R>, Option<Value>)
where
    R: Body + From<Bytes> + From<String>,
{
    let (parts, body) = resp.into_parts();
    let Ok(collected) = body.collect().await else {
        return (plain(StatusCode::INTERNAL_SERVER_ERROR, "response body unreadable"), None);
    };
    let bytes = collected.to_bytes();
    let headers: Vec<_> = parts
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let copy = (bytes.len() <= MAX_BODY).then(
        || json!({"status": parts.status.as_u16(), "headers": headers, "body": body_json(&bytes)}),
    );
    (Response::from_parts(parts, R::from(bytes)), copy)
}

/// The `start` frame of a request, or its `skip` frame when the body is over the limit.
fn start_frame(parts: &http::request::Parts, bytes: &Bytes) -> Value {
    let target = parts.uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str);
    if bytes.len() > MAX_BODY {
        return skip_frame(target, TOO_LARGE);
    }
    let headers = parts
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned()));
    let body = body_json(bytes);
    json!({"t": "start", "req": {
        "method": parts.method.as_str(), "target": target,
        "headers": headers.collect::<Vec<_>>(), "body": body,
    }})
}

async fn handle<S, B, R>(
    active: Option<(Arc<Client>, Mode)>,
    mut inner: S,
    req: Request<B>,
) -> Result<Response<R>, S::Error>
where
    S: Service<Request<B>, Response = Response<R>>,
    B: Body + From<Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    R: Body + From<Bytes> + From<String>,
{
    let Some((client, mode)) = active else { return inner.call(req).await };
    let (parts, body) = req.into_parts();
    // A body is read whole, as the app would, so the app gets the same bytes either way.
    let Ok(collected) = body.collect().await else {
        return Ok(plain(StatusCode::BAD_REQUEST, "request body unreadable"));
    };
    let bytes = collected.to_bytes();
    let header = |name| parts.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let op_id = match mode {
        Mode::Replay => header(OP_HEADER),
        Mode::Record => new_id(16),
    };
    let trace = header(TRACE_HEADER).filter(|t| valid_id(t)).or_else(|| new_id(32));
    let parent = header(PARENT_HEADER).filter(|p| valid_id(p));
    // A large body in replay is not the recorded request, which was within the limit.
    let runs = mode == Mode::Record || bytes.len() <= MAX_BODY;
    let (Some(op_id), Some(trace)) = (op_id.filter(|_| runs), trace) else {
        return inner.call(Request::from_parts(parts, B::from(bytes))).await;
    };
    let ids = (op_id, trace, parent);
    // A replay that gives up on a request reports that it got no answer, so it wants no `end`.
    let dropped = (mode == Mode::Record).then_some(CLIENT_GONE);
    let started = begin(&client, mode, ids, start_frame(&parts, &bytes), dropped).await;
    let req = Request::from_parts(parts, B::from(bytes));
    let Some((open, reply)) = started else {
        return match mode {
            Mode::Replay => {
                let text = format!("reproit: {NO_REPLAY_DATA}");
                Ok(plain(StatusCode::INTERNAL_SERVER_ERROR, &text))
            }
            Mode::Record => inner.call(req).await,
        };
    };
    let guarded = AssertUnwindSafe(async { inner.call(req).await }).catch_unwind();
    // Replay always captures. Record captures only when the engine asked for this op.
    let want = mode == Mode::Replay || reply["capture_response"] == true;
    let (status, error, response, out) = match OP.scope(open.op.clone(), guarded).await {
        Ok(Ok(resp)) => {
            let (resp, copy) = if want { buffer_response(resp).await } else { (resp, None) };
            (resp.status().as_u16(), Value::Null, copy, Ok(resp))
        }
        Ok(Err(err)) => (500, Value::Null, None, Err(err)),
        Err(_) => {
            let resp = plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
            (500, PANIC.take().unwrap_or(Value::Null), None, Ok(resp))
        }
    };
    open.finish((status, error, response), false).await;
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
