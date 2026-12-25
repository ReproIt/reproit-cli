//! Passes a response on as it arrives, copies it for the engine, and sends `end` before its last
//! byte.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use axum_core::body::Body;
use axum_core::{BoxError, Error};
use bytes::Bytes;
use http::{Response, StatusCode, header::CONTENT_LENGTH};
use http_body::{Body as HttpBody, Frame, SizeHint};
use serde_json::{Value, json};

use crate::layer::{MAX_BODY, Open, body_json, panic_identity};
use crate::op::OP;
use crate::request_body::after;

/// Gives the response back with the same head and body. `head` says that the request was a HEAD.
/// A server never reads a body that the client does not get, so that op ends at once.
pub(crate) async fn tap(mut open: Open, resp: Response<Body>, head: bool) -> Response<Body> {
    let status = resp.status();
    let headers: Vec<_> = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let copy = Copy { status: status.as_u16(), headers: json!(headers), bytes: Some(Vec::new()) };
    let declared = resp.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok());
    let left = declared.or_else(|| resp.body().size_hint().exact());
    let bodiless = head
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    if bodiless || left == Some(0) || resp.body().is_end_stream() {
        open.finish(copy.outcome(), false).await;
        return resp;
    }
    // A client that goes away in the middle does not hide a failure.
    if status.is_server_error() && open.dropped.is_some() {
        open.dropped = Some((status.as_u16(), Value::Null));
    }
    resp.map(|body| Body::new(Tapped { body, left, state: State::Open(open, copy) }))
}

/// What `end` says about the response.
struct Copy {
    status: u16,
    headers: Value,
    /// `None` past the limit: never a cut-off body.
    bytes: Option<Vec<u8>>,
}

impl Copy {
    fn add(&mut self, data: &Bytes) {
        self.bytes = self.bytes.take().filter(|b| b.len() + data.len() <= MAX_BODY).map(|mut b| {
            b.extend_from_slice(data);
            b
        });
    }

    fn outcome(self) -> (u16, Value, Option<Value>) {
        let Self { status, headers, bytes } = self;
        let response =
            bytes.map(|b| json!({"status": status, "headers": headers, "body": body_json(&b)}));
        (status, Value::Null, response)
    }
}

type Item = Option<Result<Frame<Bytes>, Error>>;

enum State {
    Open(Open, Copy),
    /// The last item waits until `end` is written. A client can stop the app as soon as it has
    /// the answer, and a signal ends the process at once, so a later `end` can be lost.
    Ending(Pin<Box<dyn Future<Output = bool> + Send>>, Item),
    Ended,
}

struct Tapped {
    body: Body,
    /// The bytes that the declared length still announces. A server reads no further.
    left: Option<u64>,
    state: State,
}

impl Tapped {
    /// True when nothing goes out after `item`. `copy` gets its data.
    fn is_last(&mut self, item: &Item) -> bool {
        let Some(Ok(frame)) = item else { return true };
        let Some(data) = frame.data_ref() else { return frame.is_trailers() };
        if let State::Open(_, copy) = &mut self.state {
            copy.add(data);
        }
        self.left = self.left.map(|left| left.saturating_sub(data.len() as u64));
        self.left == Some(0) || self.body.is_end_stream()
    }
}

impl HttpBody for Tapped {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if let State::Open(open, _) = &mut this.state {
            // A stream can make calls too, and its op is still open.
            let poll = || Pin::new(&mut this.body).poll_frame(cx);
            let polled = catch_unwind(AssertUnwindSafe(|| OP.sync_scope(open.op.clone(), poll)));
            let item = ready!(polled.unwrap_or_else(|panic| {
                // The drop of `open` sends it.
                open.dropped = open.dropped.take().map(|_| (500, panic_identity()));
                resume_unwind(panic)
            }));
            if !this.is_last(&item) {
                return Poll::Ready(item.map(|frame| frame.map_err(Error::into_inner)));
            }
            let State::Open(open, copy) = std::mem::replace(&mut this.state, State::Ended) else {
                return Poll::Ready(None);
            };
            let outcome = match &item {
                Some(Err(err)) => {
                    let message = err.to_string();
                    let error = json!({"kind": "body_error", "message": message, "frame": null});
                    (500, error, None)
                }
                _ => copy.outcome(),
            };
            this.state = State::Ending(Box::pin(open.finish(outcome, false)), item);
        }
        if let State::Ending(end, item) = &mut this.state {
            ready!(end.as_mut().poll(cx));
            let item = item.take();
            this.state = State::Ended;
            return Poll::Ready(item.map(|frame| frame.map_err(Error::into_inner)));
        }
        Pin::new(&mut this.body).poll_frame(cx).map_err(Error::into_inner)
    }

    fn is_end_stream(&self) -> bool {
        !matches!(self.state, State::Ending(..)) && self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let held = match &self.state {
            State::Ending(_, Some(Ok(frame))) => Some(frame),
            _ => None,
        };
        after(held.into_iter(), &self.body.size_hint())
    }
}
