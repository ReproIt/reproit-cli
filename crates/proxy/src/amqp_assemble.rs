//! Puts a `Basic.Publish` back together from its method, content header, and body frames, one
//! publish at a time on each channel. Record and replay share it.

use std::collections::HashMap;

use reproit_record::{Body, Call, OpId};

use crate::amqp_codec::{ContentHeader, content_header, publish_args};
use crate::{MAX_FRAME_BYTES, ProxyError, check_size};

/// Publishes in assembly at once. A client over this is relayed without recording.
const MAX_OPEN: usize = 64;

enum Stage<T> {
    /// The method frame came. The content header is next.
    Header,
    Body {
        expected: usize,
        headers: Vec<(String, String)>,
        data: Vec<u8>,
        extra: T,
    },
}

struct Open<T> {
    exchange: String,
    routing_key: String,
    stage: Stage<T>,
}

/// A publish that is complete. `extra` is what the caller made when the content header came.
pub(crate) struct Done<T> {
    pub(crate) channel: u16,
    pub(crate) call: Call,
    pub(crate) extra: T,
}

pub(crate) struct Assembler<T> {
    open: HashMap<u16, Open<T>>,
}

impl<T> Default for Assembler<T> {
    fn default() -> Self {
        Self { open: HashMap::new() }
    }
}

impl<T> Assembler<T> {
    /// `Basic.Publish` arrived on `channel`.
    pub(crate) fn method(&mut self, channel: u16, args: &[u8]) -> Result<(), ProxyError> {
        let (exchange, routing_key) = publish_args(args)?;
        if self.open.len() >= MAX_OPEN || self.open.contains_key(&channel) {
            return Err(ProxyError::Unsupported("too many open amqp publishes"));
        }
        self.open.insert(channel, Open { exchange, routing_key, stage: Stage::Header });
        Ok(())
    }

    /// The content header arrived. `start` runs once, with the op tag from the headers, since
    /// the tag is only known here. It makes the value that goes into `Done::extra`.
    pub(crate) fn header(
        &mut self,
        channel: u16,
        payload: &[u8],
        start: impl FnOnce(Option<&OpId>) -> T,
    ) -> Result<Option<Done<T>>, ProxyError> {
        let ContentHeader { class, body_size, headers } = content_header(payload)?;
        let open = self.open.get_mut(&channel).ok_or(ProxyError::Malformed("amqp stray header"))?;
        if class != 60 || !matches!(open.stage, Stage::Header) {
            return Err(ProxyError::Malformed("amqp unexpected content header"));
        }
        let expected = usize::try_from(body_size).unwrap_or(usize::MAX);
        check_size(expected)?;
        let extra = start(op_tag(&headers).as_ref());
        open.stage = Stage::Body { expected, headers, data: Vec::new(), extra };
        Ok(self.finish_if_full(channel))
    }

    pub(crate) fn body(
        &mut self,
        channel: u16,
        payload: &[u8],
    ) -> Result<Option<Done<T>>, ProxyError> {
        let open = self.open.get_mut(&channel).ok_or(ProxyError::Malformed("amqp stray body"))?;
        let Stage::Body { expected, data, .. } = &mut open.stage else {
            return Err(ProxyError::Malformed("amqp body before header"));
        };
        if data.len() + payload.len() > (*expected).min(MAX_FRAME_BYTES) {
            return Err(ProxyError::Malformed("amqp body over its declared size"));
        }
        data.extend_from_slice(payload);
        Ok(self.finish_if_full(channel))
    }

    fn finish_if_full(&mut self, channel: u16) -> Option<Done<T>> {
        let full = matches!(
            self.open.get(&channel),
            Some(Open { stage: Stage::Body { expected, data, .. }, .. }) if data.len() == *expected
        );
        if !full {
            return None;
        }
        let Open { exchange, routing_key, stage } = self.open.remove(&channel)?;
        let Stage::Body { headers, data, extra, .. } = stage else { return None };
        let body = Body::from_bytes(&data);
        Some(Done { channel, call: Call::Amqp { exchange, routing_key, headers, body }, extra })
    }

    /// Forgets the publish in assembly on `channel` and every other, and returns their extras.
    pub(crate) fn take_all(&mut self) -> Vec<T> {
        self.open
            .drain()
            .filter_map(|(_, open)| match open.stage {
                Stage::Body { extra, .. } => Some(extra),
                Stage::Header => None,
            })
            .collect()
    }

    /// Forgets the publish in assembly on `channel`, for a channel that closed.
    pub(crate) fn close(&mut self, channel: u16) -> Option<T> {
        match self.open.remove(&channel)?.stage {
            Stage::Body { extra, .. } => Some(extra),
            Stage::Header => None,
        }
    }
}

fn op_tag(headers: &[(String, String)]) -> Option<OpId> {
    crate::header_op(headers)
}
