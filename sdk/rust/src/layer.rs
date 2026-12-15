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

use crate::OP_HEADER;
use crate::client::Client;
use crate::op::{Mode, OP, Op, Ticks, os_bytes};

/// Replay waits for ticks, and its cap only ends a hung engine.
const RECORD_WAIT: Duration = Duration::from_secs(2);
const REPLAY_WAIT: Duration = Duration::from_secs(3600);
/// Larger bodies run unrecorded.
const MAX_BODY: usize = 4 * 1024 * 1024;

thread_local! {
    static PANIC: Cell<Option<Value>> = const { Cell::new(None) };
}

/// Tower layer for inbound HTTP. It does nothing when `REPROIT_CONTROL` is unset.
#[derive(Clone)]
pub struct ReproitLayer {
    active: Option<(Arc<Client>, Mode)>,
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
                // Cargo gives workspace crates relative paths, and registry crates and std
                // absolute ones. Rust has no exception type name, so every panic is "panic".
                let frame = site.filter(|s| !Path::new(s).is_absolute());
                let message = info.payload_as_str().unwrap_or_default();
                PANIC.set(Some(json!({"kind": "panic", "message": message, "frame": frame})));
                prev(info);
            }));
        });
        Self { active: Some((Arc::new(Client::new(addr.into())), mode)) }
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
    R: From<String> + Send + 'static,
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
        let mut inner = std::mem::replace(&mut self.inner, ready);
        match self.active.clone() {
            Some((client, mode)) => Box::pin(handle(client, mode, inner, req)),
            None => Box::pin(inner.call(req)),
        }
    }
}

fn open(mode: Mode, id: &str, reply: Option<&Value>) -> Option<Arc<Op>> {
    let reply = reply?;
    let ticks = match (mode, reply["t"].as_str()) {
        (Mode::Record, Some("ok")) => None,
        (Mode::Replay, Some("ticks")) => {
            Some(serde_json::from_value::<Ticks>(reply["ticks"].clone()).ok()?)
        }
        _ => return None,
    };
    Some(Arc::new(Op::new(id.to_owned(), ticks)))
}

fn plain<R: From<String>>(status: StatusCode, msg: &str) -> Response<R> {
    let mut resp = Response::new(R::from(msg.to_owned()));
    *resp.status_mut() = status;
    resp
}

fn capture(parts: &http::request::Parts, bytes: &Bytes) -> Value {
    let headers = parts
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned()));
    let body = match std::str::from_utf8(bytes) {
        Ok(text) => json!({"text": text}),
        Err(_) => json!({"b64": STANDARD.encode(bytes)}),
    };
    let target = parts.uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str);
    json!({
        "method": parts.method.as_str(), "target": target,
        "headers": headers.collect::<Vec<_>>(), "body": body,
    })
}

async fn handle<S, B, R>(
    client: Arc<Client>,
    mode: Mode,
    mut inner: S,
    req: Request<B>,
) -> Result<Response<R>, S::Error>
where
    S: Service<Request<B>, Response = Response<R>>,
    B: Body + From<Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    R: From<String>,
{
    let (parts, body) = req.into_parts();
    // A body is read whole, as the app would, so the app gets the same bytes either way.
    let Ok(collected) = body.collect().await else {
        return Ok(plain(StatusCode::BAD_REQUEST, "request body unreadable"));
    };
    let bytes = collected.to_bytes();
    let op_id = match mode {
        Mode::Replay => {
            parts.headers.get(OP_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned)
        }
        Mode::Record => os_bytes::<8>().map(|b| format!("{:016x}", u64::from_be_bytes(b))),
    };
    let Some(op_id) = op_id.filter(|_| bytes.len() <= MAX_BODY) else {
        return inner.call(Request::from_parts(parts, B::from(bytes))).await;
    };
    let wait = if mode == Mode::Replay { REPLAY_WAIT } else { RECORD_WAIT };
    let start = json!({"t": "start", "op": op_id, "req": capture(&parts, &bytes)});
    let reply = client.request(start, wait).await;
    let req = Request::from_parts(parts, B::from(bytes));
    let Some(op) = open(mode, &op_id, reply.as_ref()) else {
        return match mode {
            Mode::Replay => Ok(plain(StatusCode::INTERNAL_SERVER_ERROR, "reproit: no ticks")),
            Mode::Record => inner.call(req).await,
        };
    };
    let guarded = AssertUnwindSafe(async { inner.call(req).await }).catch_unwind();
    let (status, error, out) = match OP.scope(op.clone(), guarded).await {
        Ok(Ok(resp)) => (resp.status().as_u16(), Value::Null, Ok(resp)),
        Ok(Err(err)) => (500, Value::Null, Err(err)),
        Err(_) => {
            let resp = plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
            (500, PANIC.take().unwrap_or(Value::Null), Ok(resp))
        }
    };
    // Replay reads nothing new, so its seen ticks are empty, as the protocol wants.
    let outcome = json!({"status": status, "error": error});
    let end =
        json!({"t": "end", "op": op.id, "outcome": outcome, "ticks": op.state().seen.clone()});
    client.notify(end, RECORD_WAIT).await;
    out
}

/// Tower layer for outbound HTTP clients. It adds `x-reproit-op` inside an op.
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
        if let Some((name, id)) = crate::op_header()
            && let Ok(value) = http::HeaderValue::from_str(&id)
        {
            req.headers_mut().insert(name, value);
        }
        self.0.call(req)
    }
}
