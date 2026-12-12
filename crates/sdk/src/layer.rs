//! Inbound HTTP: the `tower` layer that turns each request into an `http`
//! operation, and `serve`, which listens on TCP in record mode and takes
//! recorded requests from the CLI in replay mode.

use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body as AxumBody, Bytes};
use axum::extract::MatchedPath;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, Response, Uri};
use futures_util::FutureExt as _;
use http_body_util::{BodyExt as _, Collected};
use reproit_engine::buffer::Recorder;
use reproit_engine::serve::{ControlClient, RunOperation, ServeError};
use reproit_record::limits::BODY_BYTES;
use reproit_record::outcome::CANCELLED;
use reproit_record::{Body, ErrorIdentity, Input, OperationId, Outcome};
use tower::ServiceExt as _;

use crate::hooks::task;
use crate::mode::{self, Mode, OPERATION, OpContext};

/// Records each request as an `http` operation in record mode. In replay
/// mode `serve` sets the operation, so the layer passes requests through.
#[derive(Clone, Copy, Debug, Default)]
pub struct Layer;

impl Layer {
    pub fn new() -> Layer {
        Layer
    }
}

impl<S> tower::Layer<S> for Layer {
    type Service = Service<S>;

    fn layer(&self, inner: S) -> Service<S> {
        Service { inner }
    }
}

#[derive(Clone, Debug)]
pub struct Service<S> {
    inner: S,
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S> tower::Service<Request<AxumBody>> for Service<S>
where
    S: tower::Service<Request<AxumBody>, Response = Response<AxumBody>> + Clone + Send + 'static,
    S::Future: Send,
    S::Error: Send,
{
    type Response = Response<AxumBody>;
    type Error = S::Error;
    type Future = BoxFuture<Result<Response<AxumBody>, S::Error>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request<AxumBody>) -> Self::Future {
        // The service that was polled ready serves this request; a clone
        // takes its place for the next one.
        let clone = self.inner.clone();
        let inner = std::mem::replace(&mut self.inner, clone);
        if mode::mode() == Mode::Record {
            Box::pin(record_request(inner, request))
        } else {
            // The fallback has no matched path, so replay can tell a removed
            // route from a 404 that a handler returns.
            if request.extensions().get::<MatchedPath>().is_some()
                && let Some(context) = mode::current()
            {
                context.mark_handled();
            }
            Box::pin(inner.oneshot(request))
        }
    }
}

async fn record_request<S>(
    inner: S,
    request: Request<AxumBody>,
) -> Result<Response<AxumBody>, S::Error>
where
    S: tower::Service<Request<AxumBody>, Response = Response<AxumBody>> + Send,
    S::Future: Send,
{
    // An outer layer already made the operation: `serve` adds one, and the
    // app may add its own.
    let nested = OPERATION.try_with(|_| ()).is_ok();
    let Some(recorder) = mode::recorder().filter(|_| !nested) else {
        return inner.oneshot(request).await;
    };
    let (parts, body) = request.into_parts();
    let name = route_name(parts.method.as_str(), &parts.extensions, parts.uri.path());
    // Decided once, before any hook runs (`[record] sample`).
    if !mode::guarded(|| recorder.sample(&name)).unwrap_or(true) {
        return not_sampled(inner, Request::from_parts(parts, body), name, recorder).await;
    }
    // The begin record comes before the body is read, so a kill while the
    // body arrives still finds the operation (decision 327).
    let context = OpContext::new(mode::next_http_id(), name.clone(), true);
    let input = |body| Input::Http {
        method: parts.method.to_string(),
        path: path_and_query(&parts.uri),
        headers: header_pairs(&parts.headers),
        body,
    };
    mode::guarded(|| recorder.begin(context.id.clone(), name, None, input(Body::Empty)));
    let mut cancel = Cancel(Some((recorder, Arc::clone(&context))));
    let (stored, body) = buffer_request(body, content_type(&parts.headers)).await;
    if stored != Body::Empty {
        mode::guarded(|| recorder.input(&context.id, input(stored)));
    }
    let request = Request::from_parts(parts, body);
    let call = AssertUnwindSafe(inner.oneshot(request)).catch_unwind();
    let (result, outcome) = match OPERATION.scope(Arc::clone(&context), call).await {
        Ok(Ok(response)) => {
            let (response, outcome) = outcome_of(response, &context).await;
            (Ok(Ok(response)), outcome)
        }
        Ok(Err(error)) => (Ok(Err(error)), failed_outcome(&context, "service_error")),
        Err(panic) => (Err(panic), failed_outcome(&context, "panic")),
    };
    cancel.0 = None;
    mode::guarded(|| recorder.end(&context.id, outcome));
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Ends the operation as cancelled when the caller drops the request before
/// its end (decision 303). The future of the handler drops first, so the
/// calls that it dropped are known by then.
struct Cancel(Option<(&'static Recorder, Arc<OpContext>)>);

impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some((recorder, context)) = self.0.take() {
            let message = "the caller dropped the request before its response".to_owned();
            let error = context.error(CANCELLED, None, message);
            mode::guarded(|| recorder.cancel(&context.id, error));
        }
    }
}

/// Reads the request body up to its limit. A larger body is passed on in
/// full, but only the digest of its first part is stored and the capture is
/// incomplete.
async fn buffer_request(mut body: AxumBody, content_type: Option<String>) -> (Body, AxumBody) {
    let mut collected: Vec<u8> = Vec::new();
    loop {
        match body.frame().await {
            None => {
                let stored = Body::capture(&collected, content_type.as_deref(), BODY_BYTES);
                return (stored, AxumBody::from(collected));
            }
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    collected.extend_from_slice(&data);
                }
                if collected.len() > BODY_BYTES {
                    let stored = Body::Digest {
                        digest: reproit_record::digest(&collected),
                        size: collected.len() as u64,
                    };
                    let head = futures_util::stream::iter([Ok::<Bytes, axum::Error>(Bytes::from(
                        collected,
                    ))]);
                    let rest = futures_util::StreamExt::chain(head, body.into_data_stream());
                    return (stored, AxumBody::from_stream(rest));
                }
            }
            Some(Err(error)) => {
                let stored = Body::capture(&collected, content_type.as_deref(), BODY_BYTES);
                let head = futures_util::stream::iter([Ok(Bytes::from(collected)), Err(error)]);
                return (stored, AxumBody::from_stream(head));
            }
        }
    }
}

/// Buffers the response body so its outcome can be stored, then rebuilds the
/// response with the same bytes. An event stream can stay open forever, so
/// it is passed on as it comes, with no stored body. The engine marks its
/// capture unsupported.
async fn outcome_of(
    response: Response<AxumBody>,
    context: &OpContext,
) -> (Response<AxumBody>, Outcome) {
    let (parts, body) = response.into_parts();
    let media = content_type(&parts.headers).unwrap_or_default();
    let media = media.split(';').next().unwrap_or_default().trim();
    let (bytes, body) = if media.eq_ignore_ascii_case("text/event-stream") {
        (Bytes::new(), body)
    } else {
        let bytes = body.collect().await.map(Collected::to_bytes);
        let bytes = bytes.unwrap_or_default();
        (bytes.clone(), AxumBody::from(bytes))
    };
    let stored = Body::capture(&bytes, content_type(&parts.headers).as_deref(), BODY_BYTES);
    let status = parts.status.as_u16();
    let error = http_error(context, status);
    // The digest is filled when the operation is captured, or before replay
    // sends the outcome: most recorded operations are never captured.
    let outcome = Outcome::undigested(status, header_pairs(&parts.headers), stored, error);
    (Response::from_parts(parts, body), outcome)
}

/// The failure of the operation, or else an error for a 5xx status.
fn http_error(context: &OpContext, status: u16) -> Option<ErrorIdentity> {
    let server = || context.error(format!("http_{status}"), None, String::new());
    context.failure().or_else(|| (status >= 500).then(server))
}

fn failed_outcome(context: &OpContext, error_type: &str) -> Outcome {
    let error = failure_of(context, error_type);
    Outcome::new(500, Vec::new(), Body::Empty, Some(error))
}

fn failure_of(context: &OpContext, error_type: &str) -> ErrorIdentity {
    context
        .failure()
        .unwrap_or_else(|| context.error(error_type, None, String::new()))
}

/// A request that `[record] sample` left out. It runs as in `off` mode, in
/// a context, so a panic, `fail`, or an error log still fails it. Only its
/// ID and method go to the journal. A failure gives an incomplete capture
/// with the request line, the request ID header, and the outcome.
async fn not_sampled<S>(
    inner: S,
    request: Request<AxumBody>,
    name: String,
    recorder: &'static Recorder,
) -> Result<Response<AxumBody>, S::Error>
where
    S: tower::Service<Request<AxumBody>, Response = Response<AxumBody>> + Send,
    S::Future: Send,
{
    let context = OpContext::new(mode::next_http_id(), name, false);
    let (method, uri) = (request.method().clone(), request.uri().clone());
    let request_id = request.headers().get(REQUEST_ID).cloned();
    mode::guarded(|| recorder.begin_unsampled(&context.id, method.as_str()));
    let call = AssertUnwindSafe(inner.oneshot(request)).catch_unwind();
    let result = OPERATION.scope(Arc::clone(&context), call).await;
    let (status, error) = match &result {
        Ok(Ok(response)) => {
            let status = response.status().as_u16();
            (status, http_error(&context, status))
        }
        Ok(Err(_)) => (500, Some(failure_of(&context, "service_error"))),
        Err(_) => (500, Some(failure_of(&context, "panic"))),
    };
    let failed = || {
        let headers = request_id
            .iter()
            .map(|v| (REQUEST_ID.to_owned(), header_text(v)));
        let input = Input::Http {
            method: method.to_string(),
            path: path_and_query(&uri),
            headers: headers.collect(),
            body: Body::Empty,
        };
        (context.name.clone(), input)
    };
    mode::guarded(|| recorder.end_unsampled(&context.id, status, error, failed));
    match result {
        Ok(response) => response,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The request ID header that links a capture to a frontend session.
const REQUEST_ID: &str = "x-request-id";

fn route_name(method: &str, extensions: &axum::http::Extensions, path: &str) -> String {
    let route = extensions
        .get::<MatchedPath>()
        .map_or(path, MatchedPath::as_str);
    format!("{method} {route}")
}

fn content_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn path_and_query(uri: &Uri) -> String {
    uri.path_and_query()
        .map_or_else(|| uri.path().to_owned(), ToString::to_string)
}

fn header_text(value: &HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

/// The headers in their order. Outbound HTTP uses it too.
pub(crate) fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    let pair = |(name, value): (&HeaderName, _)| (name.as_str().to_owned(), header_text(value));
    headers.iter().map(pair).collect()
}

/// A TCP listener, like `tokio::net::TcpListener`. In replay mode it binds no
/// socket: the sandbox denies the network, and `serve` takes the recorded
/// requests from the CLI.
#[derive(Debug)]
pub struct TcpListener(Option<tokio::net::TcpListener>);

impl TcpListener {
    pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<TcpListener> {
        if mode::mode() == Mode::Replay {
            return Ok(TcpListener(None));
        }
        tokio::net::TcpListener::bind(addr)
            .await
            .map(|listener| TcpListener(Some(listener)))
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        let unbound = || io::Error::other("replay mode binds no socket");
        self.0.as_ref().ok_or_else(unbound)?.local_addr()
    }
}

type SendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What `serve` listens on: a `reproit::net::TcpListener`, a
/// `tokio::net::TcpListener`, or an address to bind.
pub trait Listen: Send {
    fn listen<'a>(self) -> SendFuture<'a, io::Result<TcpListener>>
    where
        Self: 'a;
}

impl Listen for TcpListener {
    fn listen<'a>(self) -> SendFuture<'a, io::Result<TcpListener>> {
        Box::pin(std::future::ready(Ok(self)))
    }
}

/// In replay mode the CLI sends the requests over the replay socket, so a
/// socket that the app bound itself gets no request and is closed. Outside
/// `--no-sandbox` the bind fails first: the sandbox denies the network.
impl Listen for tokio::net::TcpListener {
    fn listen<'a>(self) -> SendFuture<'a, io::Result<TcpListener>> {
        let bound = (mode::mode() != Mode::Replay).then_some(self);
        Box::pin(std::future::ready(Ok(TcpListener(bound))))
    }
}

/// An address by reference: `&str`, `&String`, `&SocketAddr`, and others.
impl<A: tokio::net::ToSocketAddrs + Sync + ?Sized> Listen for &A {
    fn listen<'a>(self) -> SendFuture<'a, io::Result<TcpListener>>
    where
        Self: 'a,
    {
        Box::pin(TcpListener::bind(self))
    }
}

/// Each owned address type of `tokio::net::ToSocketAddrs`. A blanket impl
/// over that trait would conflict with the impl for the tokio listener.
macro_rules! listen_on_address {
    ($($address:ty),+) => {$(
        impl Listen for $address {
            fn listen<'a>(self) -> SendFuture<'a, io::Result<TcpListener>>
            where
                Self: 'a,
            {
                Box::pin(TcpListener::bind(self))
            }
        }
    )+};
}

listen_on_address!(
    String,
    (&str, u16),
    (String, u16),
    std::net::SocketAddr,
    std::net::SocketAddrV4,
    std::net::SocketAddrV6,
    (std::net::IpAddr, u16),
    (std::net::Ipv4Addr, u16),
    (std::net::Ipv6Addr, u16)
);

/// Serves the app with `Layer` on the router, like `axum::serve`. Await it. In
/// record and off mode it serves on TCP until `SIGTERM` or Ctrl-C, or the
/// signal of `with_graceful_shutdown`. Then it finishes the open requests,
/// drains the capture uploads (`shutdown`), and returns. In replay mode it
/// runs each recorded operation the CLI sends and returns when the CLI is
/// done.
pub fn serve<'a>(listener: impl Listen + 'a, router: axum::Router) -> Serve<'a> {
    Serve {
        listener: listener.listen(),
        router: router.layer(Layer),
        signal: Box::pin(terminated()),
    }
}

#[must_use = "serve does nothing until it is awaited"]
pub struct Serve<'a> {
    listener: SendFuture<'a, io::Result<TcpListener>>,
    router: axum::Router,
    signal: SendFuture<'static, ()>,
}

impl Serve<'_> {
    pub fn with_graceful_shutdown(self, signal: impl Future<Output = ()> + Send + 'static) -> Self {
        Serve {
            signal: Box::pin(signal),
            ..self
        }
    }
}

impl<'a> std::future::IntoFuture for Serve<'a> {
    type Output = io::Result<()>;
    type IntoFuture = SendFuture<'a, io::Result<()>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let listener = self.listener.await?;
            mode::finish_startup();
            let Some(listener) = listener.0 else {
                return replay_loop(self.router).await.map_err(io::Error::other);
            };
            let served = axum::serve(listener, self.router)
                .with_graceful_shutdown(self.signal)
                .await;
            mode::shutdown().await;
            served
        })
    }
}

/// `SIGTERM` or Ctrl-C. When no handler can be installed the server keeps
/// running, as it would without the SDK.
async fn terminated() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let terminate = async {
            match signal(SignalKind::terminate()) {
                Ok(mut stream) => drop(stream.recv().await),
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = interrupt => {}
            () = terminate => {}
        }
    }
    #[cfg(not(unix))]
    interrupt.await;
}

/// Runs each operation the CLI starts as its own task, so operations that the
/// CLI starts before an earlier one ends run at the same time (seeded replay
/// of a race). Strict replay starts one at a time, so it stays in order.
async fn replay_loop(router: axum::Router) -> Result<(), ServeError> {
    let (socket, token) = mode::replay_socket()
        .ok_or_else(|| ServeError::Message("replay socket environment is missing".into()))?;
    let control = ControlClient::connect(&socket, &token, mode::SDK_NAME, mode::SDK_VERSION)?;
    let mut outcomes = control.try_clone()?;
    let mut runs = read_runs(control)?;
    let mut running = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            next = runs.recv() => match next {
                Some(Ok(operation)) => drop(running.spawn(run_operation(router.clone(), operation))),
                Some(Err(error)) => return Err(error),
                // The CLI is done. It waits for every outcome it needs first.
                None => return Ok(()),
            },
            Some(done) = running.join_next() => {
                let (id, outcome, handled) =
                    done.map_err(|error| ServeError::Message(error.to_string()))?;
                outcomes.send_outcome(id, outcome, handled)?;
            }
        }
    }
}

/// The operations the CLI starts at most ahead of the dispatcher. More than a
/// capture holds, so the reader never waits in practice.
const RUNS_QUEUED: usize = 256;

/// Reads `run` messages on a thread, because the control client blocks. The
/// channel closes when the CLI is done or the socket fails.
fn read_runs(
    mut control: ControlClient,
) -> Result<tokio::sync::mpsc::Receiver<Result<RunOperation, ServeError>>, ServeError> {
    let (sender, receiver) = tokio::sync::mpsc::channel(RUNS_QUEUED);
    let read = move || {
        while let Some(next) = control.next_operation().transpose() {
            let failed = next.is_err();
            if sender.blocking_send(next).is_err() || failed {
                return;
            }
        }
    };
    std::thread::Builder::new()
        .name("reproit-replay-control".into())
        .spawn(read)?;
    Ok(receiver)
}

async fn run_operation(
    router: axum::Router,
    operation: RunOperation,
) -> (OperationId, Outcome, bool) {
    let id = operation.id.clone();
    let context = OpContext::new(operation.id, operation.name.clone(), true);
    let missing = operation.input.body_missing();
    let padded = operation
        .body_bytes
        .and_then(|bytes| usize::try_from(bytes).ok());
    let outcome = match operation.input {
        Input::Http {
            method,
            path,
            headers,
            body,
        } => {
            let sent = (&body, missing, padded.unwrap_or(0));
            let Some(request) = build_request(&method, &path, &headers, sent) else {
                return (id, failed_outcome(&context, "replay_request"), false);
            };
            let call = AssertUnwindSafe(router.oneshot(request)).catch_unwind();
            match OPERATION.scope(Arc::clone(&context), call).await {
                Ok(Ok(response)) => {
                    let mut outcome = outcome_of(response, &context).await.1;
                    outcome.body_digest = outcome.body.digest();
                    outcome
                }
                Ok(Err(infallible)) => match infallible {},
                Err(_) => failed_outcome(&context, "panic"),
            }
        }
        Input::Job { message } => {
            task::run_job_operation(Arc::clone(&context), &operation.name, message).await
        }
        Input::Startup {} | Input::Task {} | Input::Cron { .. } => {
            failed_outcome(&context, "unsupported_operation")
        }
    };
    (id, outcome, context.handled())
}

fn build_request(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    (body, missing, padded): (&Body, bool, usize),
) -> Option<Request<AxumBody>> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    if missing {
        // The body never came in production, so the app waits for it until
        // the CLI ends the replay at the recorded crash (decision 328).
        let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        return builder.body(AxumBody::from_stream(never)).ok();
    }
    let mut bytes = body.to_bytes().unwrap_or_default();
    // Spaces up to the declared length, so a body limit acts as it did (decision 434).
    bytes.resize(bytes.len().max(padded), b' ');
    builder.body(AxumBody::from(bytes)).ok()
}
