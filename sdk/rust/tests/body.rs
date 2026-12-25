//! The layer must not change what the client or the handler sees. Each case runs over a real
//! socket without the layer, with it, and with a captured response, and the bytes must be equal.

mod common;

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{fake, frames_of, record_ok};
use futures::{StreamExt as _, stream};
use http_body::{Frame, SizeHint};
use reproit::{Mode, ReproitLayer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt as _;
use tower_http::limit::RequestBodyLimitLayer;

const CAP: usize = 4 << 20;
/// Longer than each limit of the layer, so a case that waits for a stream to end fails.
const HANG: Duration = Duration::from_secs(5);

type Log = Arc<Mutex<Vec<String>>>;

fn note(log: &Log, line: String) {
    log.lock().unwrap().push(line);
}

async fn next_frame(body: &mut Body) -> Option<Result<Frame<Bytes>, axum::Error>> {
    std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
}

/// Logs all that a handler can see of the body: its length, bytes, trailers, and error.
async fn read(State(log): State<Log>, mut body: Body) -> &'static str {
    note(&log, format!("exact {:?}, empty {}", body.size_hint().exact(), body.is_end_stream()));
    let (mut size, mut sum) = (0, 0_u64);
    while let Some(frame) = next_frame(&mut body).await {
        match frame.map(Frame::into_data) {
            Ok(Ok(data)) => {
                size += data.len();
                sum = data.iter().fold(sum, |s, b| s.wrapping_mul(31).wrapping_add((*b).into()));
            }
            Ok(Err(other)) => note(&log, format!("trailers {:?}", other.into_trailers())),
            Err(err) => {
                note(&log, format!("error {err}"));
                break;
            }
        }
    }
    note(&log, format!("{size} bytes, sum {sum}"));
    "read"
}

/// Answers each frame when it arrives.
async fn duplex(body: Body) -> Body {
    Body::from_stream(body.into_data_stream())
}

struct Dropped(Log);

impl Drop for Dropped {
    fn drop(&mut self) {
        note(&self.0, "stream dropped".into());
    }
}

/// An event stream with no end.
async fn events(State(log): State<Log>) -> Response {
    let guard = Dropped(log);
    let events = stream::unfold((guard, 0), |(guard, n)| async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Some((Ok::<_, Infallible>(format!("data: {n}\n\n")), (guard, n + 1)))
    });
    ([("content-type", "text/event-stream")], Body::from_stream(events)).into_response()
}

/// Like a gRPC answer: the status is in the trailers.
async fn trailers() -> Response {
    let mut map = HeaderMap::new();
    map.insert("grpc-status", HeaderValue::from_static("13"));
    let frames = [Frame::data(Bytes::from("part")), Frame::trailers(map)];
    let body = http_body_util::StreamBody::new(stream::iter(frames.map(Ok::<_, Infallible>)));
    ([("trailer", "grpc-status")], Body::new(body)).into_response()
}

async fn broken() -> Body {
    let parts = stream::iter([Ok("part"), Err(std::io::Error::other("lost the database"))]);
    // The pause makes sure that the first part is on the wire before the error.
    Body::from_stream(parts.then(|part| async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        part
    }))
}

/// A stream with a declared length: the server reads no further than that.
async fn sized() -> Response {
    let parts = stream::iter(["ab", "cd"].map(Ok::<_, Infallible>));
    ([("content-length", "4")], Body::from_stream(parts)).into_response()
}

fn app(layer: Option<&ReproitLayer>, log: &Log) -> Router {
    let wrap = |router: Router<Log>| match layer {
        Some(layer) => router.layer(layer.clone()),
        None => router,
    };
    let sink = |body: Bytes| async move { format!("{} bytes", body.len()) };
    let inside = Router::new()
        .route("/read", post(read))
        .route("/early", post(|| async { "early" }))
        .route("/duplex", post(duplex))
        .route("/events", get(events))
        .route("/trailers", get(trailers))
        .route("/broken", get(broken))
        .route("/sized", get(sized))
        .route("/text", get(|| async { "text" }))
        .route("/none", get(|| async { StatusCode::NO_CONTENT }))
        .route("/default", post(sink).layer(DefaultBodyLimit::max(1024)))
        .route("/tower", post(sink).layer(RequestBodyLimitLayer::new(1024)));
    let outside = Router::new().route("/outside", post(sink));
    let outside = wrap(outside).layer(RequestBodyLimitLayer::new(1024));
    wrap(inside).merge(outside).with_state(log.clone())
}

#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// Reads to the end of the connection.
    Finish,
    /// Waits for this text, sends the rest of the request, and reads to the end.
    Reply(&'static str, &'static str),
    /// Waits for this text and goes away.
    Leave(&'static str),
    /// Sends one byte at a time for ever.
    Trickle,
    /// Closes its sending side in the middle of the request.
    Cut,
}

struct Case {
    name: &'static str,
    request: Vec<u8>,
    then: Then,
    /// `start`, or the reason of the `skip`.
    opens: &'static str,
    status: u16,
    /// The body in the captured response.
    captured: Option<&'static str>,
}

fn case(
    (name, request, then): (&'static str, Vec<u8>, Then),
    opens: &'static str,
    status: u16,
    captured: Option<&'static str>,
) -> Case {
    Case { name, request, then, opens, status, captured }
}

fn sent(line: &str, head: &str, body: &[u8]) -> Vec<u8> {
    let mut out =
        format!("{line} HTTP/1.1\r\nhost: a\r\nconnection: close\r\n{head}\r\n").into_bytes();
    out.extend_from_slice(body);
    out
}

fn known(path: &str, size: usize) -> Vec<u8> {
    sent(&format!("POST {path}"), &format!("content-length: {size}\r\n"), &vec![b'x'; size])
}

/// A chunked request with no last chunk.
fn chunked(path: &str, size: usize) -> Vec<u8> {
    let mut body = Vec::new();
    for _ in 0..size.div_ceil(1024) {
        body.extend_from_slice(format!("400\r\n{}\r\n", "x".repeat(1024)).as_bytes());
    }
    sent(&format!("POST {path}"), "transfer-encoding: chunked\r\n", &body)
}

fn ended(mut request: Vec<u8>, end: &str) -> Vec<u8> {
    request.extend_from_slice(end.as_bytes());
    request
}

fn cases() -> Vec<Case> {
    let get = |path: &str| sent(&format!("GET {path}"), "", b"");
    let text = "transfer-encoding: chunked\r\ntrailer: x-sum\r\n";
    let with_trailers = sent("POST /read", text, b"2\r\nhi\r\n0\r\nx-sum: 7\r\n\r\n");
    let duplex = sent("POST /duplex", "transfer-encoding: chunked\r\n", b"3\r\none\r\n");
    let cut = sent("POST /read", "content-length: 9\r\n", b"part");
    let (gone, done, refused) = ("0\r\n\r\n", Then::Finish, "length limit exceeded");
    vec![
        case(("small body", known("/read", 2), done), "start", 200, Some("read")),
        case(("exact limit", known("/read", CAP), done), "start", 200, Some("read")),
        case(("over the cap", known("/read", CAP + 1), done), "too_large", 200, Some("read")),
        case(
            ("over the cap, chunked", ended(chunked("/read", CAP + 1), gone), done),
            "too_large",
            200,
            Some("read"),
        ),
        case(("extractor limit", known("/default", 2048), done), "start", 413, None),
        case(
            ("extractor limit, chunked", ended(chunked("/default", 2048), gone), done),
            "start",
            413,
            None,
        ),
        case(("layer limit", known("/tower", 2048), done), "start", 413, Some(refused)),
        case(
            ("layer limit, chunked", ended(chunked("/tower", 2048), gone), done),
            "start",
            413,
            None,
        ),
        case(
            ("limit outside, chunked", ended(chunked("/outside", 2048), gone), done),
            "unreadable",
            413,
            None,
        ),
        case(
            ("duplex", duplex, Then::Reply("one", "3\r\ntwo\r\n0\r\n\r\n")),
            "unreadable",
            200,
            Some("onetwo"),
        ),
        case(
            ("answer before the body ends", chunked("/early", 1), Then::Trickle),
            "unreadable",
            200,
            Some("early"),
        ),
        case(("request trailers", with_trailers, done), "start", 200, Some("read")),
        case(("cut upload", cut, Then::Cut), "unreadable", 200, Some("read")),
        case(("endless events", get("/events"), Then::Leave("data: 3\n\n")), "start", 499, None),
        case(
            ("response trailers", sent("GET /trailers", "te: trailers\r\n", b""), done),
            "start",
            200,
            Some("part"),
        ),
        case(("error in the stream", get("/broken"), done), "start", 500, None),
        case(("declared length", get("/sized"), done), "start", 200, Some("abcd")),
        case(("plain text", get("/text"), done), "start", 200, Some("text")),
        case(("HEAD", sent("HEAD /text", "", b""), done), "start", 200, Some("")),
        case(("no content", get("/none"), done), "start", 204, Some("")),
    ]
}

/// What the client got, without the date, and what the handler saw.
async fn exchange(case: &Case, layer: Option<&ReproitLayer>) -> (String, Vec<String>) {
    let log = Log::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app(layer, &log);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let (mut rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let (request, then) = (case.request.clone(), case.then);
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let writer = tokio::spawn(async move {
        // A server that refuses the request can close before it has read everything.
        let _ = wr.write_all(&request).await;
        match then {
            Then::Reply(_, rest) => {
                let _ = wait.await;
                let _ = wr.write_all(rest.as_bytes()).await;
            }
            Then::Trickle => {
                while wr.write_all(b"1\r\nx\r\n").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            Then::Cut => drop(wr.shutdown().await),
            Then::Finish | Then::Leave(_) => {}
        }
        std::future::pending::<()>().await;
        drop(wr);
    });
    let (mut got, mut go) = (Vec::new(), Some(go));
    let reading = async {
        while rd.read_buf(&mut got).await.is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&got);
            match then {
                Then::Reply(first, _) if text.contains(first) => drop(go.take()),
                Then::Leave(last) if text.contains(last) => break,
                _ => {}
            }
        }
    };
    let hung = tokio::time::timeout(HANG, reading).await.is_err();
    writer.abort();
    drop(rd);
    let _ = writer.await;
    let mut wire = String::from_utf8_lossy(&got).into_owned();
    if let Then::Leave(last) = then
        && let Some(at) = wire.find(last)
    {
        wire.truncate(at + last.len());
        for _ in 0..200 {
            if !log.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    server.abort();
    let mut lines: Vec<&str> = wire.split('\n').filter(|l| !l.starts_with("date: ")).collect();
    if hung {
        lines.push("HUNG");
    }
    let seen = log.lock().unwrap().clone();
    (lines.join("\n"), seen)
}

/// Compares the frames of one case with its row.
async fn check_frames(case: &Case, frames: &common::Frames, capture: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    let all = frames.lock().unwrap().clone();
    let opened: Vec<_> = all.iter().filter(|f| f["t"] == "start" || f["t"] == "skip").collect();
    let opens: Vec<_> =
        opened.iter().map(|f| f["reason"].as_str().unwrap_or("start").to_owned()).collect();
    if opens != [case.opens] {
        return vec![format!("opened {opens:?}, not {:?}", case.opens)];
    }
    let body = opened[0]["req"]["body"]["text"].as_str();
    let size = case.request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    if case.request.starts_with(b"POST /read HTTP/1.1\r\nhost: a\r\nconnection: close\r\ncontent")
        && body.is_some_and(|b| b.as_bytes() != &case.request[size..])
    {
        wrong.push("start has another body".into());
    }
    let ends = frames_of(frames, "end", 1).await;
    let outcome = &ends[0]["outcome"];
    if ends.len() != 1 || ends[0]["op"] != opened[0]["op"] {
        wrong.push(format!("{} ends", ends.len()));
    }
    // Without a capture, `end` leaves before the body, so it cannot know how the body ends.
    let status = if capture || case.status < 499 { case.status } else { 200 };
    if outcome["status"] != status {
        wrong.push(format!("status {} is not {status}", outcome["status"]));
    }
    let text = outcome["response"]["body"]["text"].as_str();
    let expected = case.captured.filter(|_| capture);
    if text != expected && !(capture && case.status == 413 && text.is_some()) {
        wrong.push(format!("captured {text:?}, not {expected:?}"));
    }
    wrong
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_layer_changes_nothing_that_the_client_or_the_handler_sees() {
    let mut wrong = Vec::new();
    for case in cases() {
        let bare = exchange(&case, None).await;
        assert!(!bare.0.contains("HUNG"), "{}: {}", case.name, bare.0);
        for capture in [false, true] {
            let reply = json!({"t": "ok", "capture_response": capture});
            let (addr, frames) = fake(move |_| Some(reply.clone())).await;
            let layer = ReproitLayer::new(&addr, Mode::Record);
            let got = exchange(&case, Some(&layer)).await;
            let name = format!("{}, capture {capture}", case.name);
            if got != bare {
                wrong.push(format!("{name}: {got:?} is not {bare:?}"));
                continue;
            }
            let frames = check_frames(&case, &frames, capture).await;
            wrong.extend(frames.into_iter().map(|w| format!("{name}: {w}")));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

static BLOCK: [u8; 1 << 16] = [b'x'; 1 << 16];

/// 256 MiB that counts what is read of it.
struct Large {
    left: u64,
    known: bool,
    pulled: Arc<AtomicU64>,
}

impl HttpBody for Large {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        self.left -= 1 << 16;
        self.pulled.fetch_add(1 << 16, SeqCst);
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&BLOCK)))))
    }

    fn size_hint(&self) -> SizeHint {
        if self.known { SizeHint::with_exact(self.left) } else { SizeHint::default() }
    }
}

#[tokio::test]
async fn a_refused_upload_is_not_buffered() {
    let (addr, _) = fake(record_ok).await;
    let router = app(Some(&ReproitLayer::new(&addr, Mode::Record)), &Log::default());
    for (known, path, most) in [
        (true, "/default", 1 << 16),
        (true, "/early", 0),
        (false, "/default", CAP as u64 + (1 << 16)),
        (false, "/early", CAP as u64 + (1 << 16)),
    ] {
        let pulled = Arc::new(AtomicU64::new(0));
        let body = Body::new(Large { left: 256 << 20, known, pulled: pulled.clone() });
        let resp = router.clone().oneshot(Request::post(path).body(body).unwrap()).await.unwrap();
        assert_eq!(resp.status(), if path == "/early" { 200 } else { 413 });
        let pulled = pulled.load(SeqCst);
        assert!(pulled <= most, "{path}, known {known}: read {pulled} bytes");
    }
}

fn asks_for_the_response(frame: &Value) -> Option<Value> {
    record_ok(frame).map(|_| json!({"t": "ok", "capture_response": true}))
}

/// The server drops a body in the middle when its client goes away. That must send one `end`,
/// and must not hide the status of a failure.
#[tokio::test]
async fn a_dropped_or_panicking_response_ends_its_op_once() {
    let (addr, frames) = fake(asks_for_the_response).await;
    let body = || Body::from_stream(stream::iter([Ok::<_, Infallible>("a"), Ok("b"), Ok("c")]));
    let panics = || {
        Body::from_stream(stream::poll_fn(|_| -> Poll<Option<Result<Bytes, Infallible>>> {
            panic!("boom")
        }))
    };
    let router = Router::new()
        .route("/ok", get(move || async move { body() }))
        .route("/fails", get(move || async move { (StatusCode::BAD_GATEWAY, body()) }))
        .route("/panics", get(move || async move { panics() }))
        .layer(ReproitLayer::new(&addr, Mode::Record));
    for (n, (path, status, kind)) in
        [("/ok", 499, None), ("/fails", 502, None), ("/panics", 500, Some("panic"))]
            .into_iter()
            .enumerate()
    {
        let req = Request::get(path).body(Body::empty()).unwrap();
        let mut resp = router.clone().oneshot(req).await.unwrap();
        // The app sees its own panic.
        let read = tokio::spawn(async move { next_frame(resp.body_mut()).await.is_some() }).await;
        assert_eq!(read.is_err(), kind.is_some());
        let outcome = &frames_of(&frames, "end", n + 1).await[n]["outcome"];
        assert_eq!((&outcome["status"], &outcome["error"]["kind"]), (&json!(status), &json!(kind)));
        assert!(outcome.get("response").is_none(), "{outcome}");
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(frames_of(&frames, "end", 3).await.len(), 3);
}

/// `end` must be written before the last byte leaves, because a client can stop the app then.
#[tokio::test]
async fn end_is_sent_before_the_last_frame() {
    for path in ["/sized", "/trailers", "/text"] {
        let (addr, frames) = fake(asks_for_the_response).await;
        let router = app(Some(&ReproitLayer::new(&addr, Mode::Record)), &Log::default());
        let req = Request::get(path).body(Body::empty()).unwrap();
        let mut body = router.oneshot(req).await.unwrap().into_body();
        let ended = || frames.lock().unwrap().iter().any(|f| f["t"] == "end");
        let mut before = Vec::new();
        while next_frame(&mut body).await.is_some() {
            // The write is done, and the engine reads it on its own task.
            tokio::time::sleep(Duration::from_millis(30)).await;
            before.push(ended());
        }
        assert_eq!(before.last(), Some(&true), "{path}: {before:?}");
        assert!(before.len() == 1 || !before[0], "{path}: {before:?}");
    }
}

/// The handler of a stalled upload starts after a short wait, not after the upload.
#[tokio::test]
async fn a_stalled_upload_delays_the_handler_only_briefly() {
    let (addr, _) = fake(record_ok).await;
    let router = app(Some(&ReproitLayer::new(&addr, Mode::Record)), &Log::default());
    let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
    let began = Instant::now();
    let answer = router.oneshot(Request::post("/early").body(body).unwrap());
    let resp = tokio::time::timeout(HANG, answer).await.expect("the handler never starts");
    assert_eq!(resp.unwrap().status(), 200);
    assert!(began.elapsed() < Duration::from_millis(1000), "{:?}", began.elapsed());
}
