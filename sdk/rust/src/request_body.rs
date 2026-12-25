//! Reads a request body ahead for the `start` frame, with a limit on bytes and time, and gives
//! the handler the same body.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum_core::body::Body;
use axum_core::{BoxError, Error};
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use tokio::time::{Instant, timeout_at};

use crate::client::{TOO_LARGE, UNREADABLE};
use crate::layer::MAX_BODY;

/// How long the handler waits for the body that `start` needs. The engine must know the op before
/// its first call, so `start` cannot wait for a body that the client sends only after an answer.
/// A longer limit records more slow uploads and delays a duplex handler more.
#[derive(Clone, Copy)]
pub(crate) struct Patience {
    /// With no new bytes. It is longer than most round trips, because an upload pauses for one.
    idle: Duration,
    /// In all, for a client that sends a little all the time.
    total: Duration,
}

impl Patience {
    pub const RECORD: Self =
        Self { idle: Duration::from_millis(250), total: Duration::from_secs(2) };
    /// Replay needs the whole request. Its engine has a time limit of its own.
    pub const REPLAY: Self =
        Self { idle: Duration::from_secs(3600), total: Duration::from_secs(3600) };
}

/// Reads `body` to its end and at most one frame past [`MAX_BODY`]. Returns the body for the
/// handler, and the bytes or the reason of the `skip` frame.
pub(crate) async fn read_ahead(
    mut body: Body,
    patience: Patience,
) -> (Body, Result<Vec<u8>, &'static str>) {
    // An unread body stays unread, so the handler or a route limit can refuse it at no cost.
    if body.size_hint().lower() > MAX_BODY as u64 {
        return (body, Err(TOO_LARGE));
    }
    if body.is_end_stream() {
        return (body, Ok(Vec::new()));
    }
    let end = Instant::now() + patience.total;
    let (mut ahead, mut bytes, mut skip) = (VecDeque::new(), Vec::new(), None);
    let (mut ended, bounded) = (false, body.size_hint().upper().is_some());
    while skip.is_none() && !ended && !body.is_end_stream() {
        let next = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
        match timeout_at(end.min(Instant::now() + patience.idle), next).await {
            Ok(None) => ended = true,
            Ok(Some(frame)) => {
                match frame.as_ref().map(Frame::data_ref) {
                    Ok(data) => bytes.extend_from_slice(data.map_or(&[], |data| &data[..])),
                    Err(_) => skip = Some(UNREADABLE),
                }
                if bytes.len() > MAX_BODY {
                    skip = Some(TOO_LARGE);
                }
                ahead.push_back(frame);
            }
            Err(_) => skip = Some(UNREADABLE),
        }
    }
    // A handler that forwards the body picks its framing from the hint, so a length that was
    // unknown stays unknown.
    let end = if bounded { SizeHint::with_exact(0) } else { SizeHint::default() };
    let rest = if ended { Err(end) } else { Ok(body) };
    (Body::new(Resumed { ahead, rest }), skip.map_or(Ok(bytes), Err))
}

/// The frames that were read ahead, also an error or trailers, and then the live rest.
struct Resumed {
    ahead: VecDeque<Result<Frame<Bytes>, Error>>,
    /// The size hint after its end, because a stream must not be polled again then.
    rest: Result<Body, SizeHint>,
}

impl HttpBody for Resumed {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let next = match (self.ahead.pop_front(), &mut self.rest) {
            (Some(frame), _) => Poll::Ready(Some(frame)),
            (None, Ok(rest)) => Pin::new(rest).poll_frame(cx),
            (None, Err(_)) => Poll::Ready(None),
        };
        // `Body::new` wraps the error again. axum looks for its length limit error at a fixed
        // depth, so one more level would turn a 413 into a 400.
        next.map_err(Error::into_inner)
    }

    fn is_end_stream(&self) -> bool {
        self.ahead.is_empty() && self.rest.as_ref().map_or(true, HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.as_ref().map_or_else(|end| *end, Body::size_hint);
        after(self.ahead.iter().filter_map(|f| f.as_ref().ok()), &rest)
    }
}

/// The size hint of `frames` followed by a body with the hint `rest`.
pub(crate) fn after<'a>(
    frames: impl Iterator<Item = &'a Frame<Bytes>>,
    rest: &SizeHint,
) -> SizeHint {
    let held: u64 = frames.filter_map(|f| f.data_ref()).map(|data| data.len() as u64).sum();
    let mut hint = SizeHint::new();
    hint.set_lower(rest.lower().saturating_add(held));
    if let Some(upper) = rest.upper() {
        hint.set_upper(upper.saturating_add(held));
    }
    hint
}
