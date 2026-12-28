//! The AMQP replay side. The proxy plays the broker: it answers the handshake and the
//! declarations with fixed replies, and answers each publish from the capture.

use std::collections::HashMap;
use std::sync::Arc;

use reproit_record::{Answer, Reply};

use crate::amqp_assemble::{Assembler, Done};
use crate::amqp_codec::{
    AMQP_HEADER, AmqpField, BODY, HEADER, HEARTBEAT, METHOD, amqp_frame, amqp_method,
    confirm_frame, encode_amqp_table, is_nack, reader, split_method,
};
use crate::pump::{Direction, Step};
use crate::reader::Reader;
use crate::{Hub, ProxyError, Replayed, Stats};

/// Channels with state at once. The tune reply allows 2047, so this bound is never hit by a
/// client that follows it.
const MAX_CHANNELS: usize = 2048;

const NOT_IMPLEMENTED: u16 = 540;

pub(crate) struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    header_seen: bool,
    assembler: Assembler<()>,
    /// Channels in confirm mode, with the tag of their last publish.
    confirms: HashMap<u16, u64>,
    queues: u32,
}

impl Replayer {
    pub(crate) fn new(hub: Arc<dyn Hub>, stats: Arc<Stats>) -> Self {
        Self {
            hub,
            stats,
            header_seen: false,
            assembler: Assembler::default(),
            confirms: HashMap::new(),
            queues: 0,
        }
    }

    fn start(out: &mut Vec<u8>) {
        let capabilities = AmqpField::Table(
            [
                "publisher_confirms",
                "exchange_exchange_bindings",
                "basic.nack",
                "consumer_cancel_notify",
                "connection.blocked",
                "authentication_failure_close",
                "per_consumer_qos",
            ]
            .map(|name| (name, AmqpField::Bool(true)))
            .to_vec(),
        );
        let properties = encode_amqp_table(&[
            ("product", AmqpField::Str("reproit")),
            ("version", AmqpField::Str("4.0.0")),
            ("capabilities", capabilities),
        ]);
        let mut args = vec![0, 9];
        args.extend_from_slice(&properties);
        args.extend_from_slice(&longstr(b"PLAIN AMQPLAIN"));
        args.extend_from_slice(&longstr(b"en_US"));
        out.extend_from_slice(&amqp_method(0, 10, 10, &args));
    }

    fn method(
        &mut self,
        channel: u16,
        (class, method): (u16, u16),
        args: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<Step, ProxyError> {
        if let Some(reply) = self.answer(channel, (class, method), args)? {
            out.extend_from_slice(&amqp_method(channel, class, reply.0, &reply.1));
        }
        match (class, method) {
            (10, 50 | 51) => Ok(Step::Close),
            _ => Ok(Step::Consumed(0)),
        }
    }

    /// The fixed reply (method id and arguments) to a method, `None` when it gets no reply.
    fn answer(
        &mut self,
        channel: u16,
        id: (u16, u16),
        args: &[u8],
    ) -> Result<Option<(u16, Vec<u8>)>, ProxyError> {
        let mut r = reader(args);
        Ok(match id {
            (10, 11) => Some((
                30,
                [&2047u16.to_be_bytes()[..], &131_072u32.to_be_bytes(), &[0, 0]].concat(),
            )),
            (10, 31) | (60, 80 | 90 | 120) | (20, 41) => {
                if id == (20, 41) {
                    self.close_channel(channel);
                }
                None
            }
            (10, 40) => Some((41, vec![0])),
            (10, 50 | 51) => (id.1 == 50).then(|| (51, Vec::new())),
            (20, 10) => Some((11, longstr(b""))),
            (20, 40) => {
                self.close_channel(channel);
                Some((41, Vec::new()))
            }
            (40, 10) => no_wait(args, 0x10, 11, Vec::new(), |r| {
                r.be_u16()?;
                r.shortstr()?;
                r.shortstr().map(drop)
            })?,
            (40, 20) => no_wait(args, 0x02, 21, Vec::new(), |r| {
                r.be_u16().and_then(|_| r.shortstr().map(drop))
            })?,
            (40, 30 | 40) => {
                let reply = if id.1 == 30 { 31 } else { 51 };
                no_wait(args, 0x01, reply, Vec::new(), |r| {
                    r.be_u16()?;
                    (0..3).try_for_each(|_| r.shortstr().map(drop))
                })?
            }
            (50, 10) => self.queue_declare(&mut r)?,
            (50, 20) => no_wait(args, 0x01, 21, Vec::new(), |r| {
                r.be_u16()?;
                (0..3).try_for_each(|_| r.shortstr().map(drop))
            })?,
            (50, 30) => no_wait(args, 0x01, 31, 0u32.to_be_bytes().to_vec(), |r| {
                r.be_u16()?;
                r.shortstr().map(drop)
            })?,
            (50, 40) => no_wait(args, 0x04, 41, 0u32.to_be_bytes().to_vec(), |r| {
                r.be_u16()?;
                r.shortstr().map(drop)
            })?,
            (50, 50) => Some((51, Vec::new())),
            (60, 10) => Some((11, Vec::new())),
            (60, 20) => self.consume(&mut r)?,
            (60, 30) => {
                let tag = r.shortstr()?;
                let wait = r.u8()? & 1 != 0;
                (!wait).then(|| (31, shortstr(&tag)))
            }
            (60, 70) => {
                self.hub.queue_read("basic.get");
                Some((72, shortstr("")))
            }
            (85, 10) => {
                if self.confirms.len() >= MAX_CHANNELS {
                    return Err(ProxyError::Unsupported("too many amqp channels"));
                }
                self.confirms.entry(channel).or_insert(0);
                (r.u8()? & 1 == 0).then(|| (11, Vec::new()))
            }
            _ => return Err(ProxyError::Unsupported("amqp method")),
        })
    }

    fn close_channel(&mut self, channel: u16) {
        self.confirms.remove(&channel);
        self.assembler.close(channel);
    }

    fn queue_declare(&mut self, r: &mut Reader<'_>) -> Result<Option<(u16, Vec<u8>)>, ProxyError> {
        r.be_u16()?;
        let mut name = r.shortstr()?;
        let bits = r.u8()?;
        if bits & 0x10 != 0 {
            return Ok(None);
        }
        if name.is_empty() {
            self.queues = self.queues.wrapping_add(1);
            name = format!("amq.gen-reproit-{}", self.queues);
        }
        let mut reply = shortstr(&name);
        reply.extend_from_slice(&[0; 8]);
        Ok(Some((11, reply)))
    }

    fn consume(&mut self, r: &mut Reader<'_>) -> Result<Option<(u16, Vec<u8>)>, ProxyError> {
        r.be_u16()?;
        r.shortstr()?;
        let mut tag = r.shortstr()?;
        let bits = r.u8()?;
        if bits & 0x08 != 0 {
            return Ok(None);
        }
        if tag.is_empty() {
            self.queues = self.queues.wrapping_add(1);
            tag = format!("amq.ctag-reproit-{}", self.queues);
        }
        Ok(Some((21, shortstr(&tag))))
    }

    /// A publish is complete: look up its reply in the capture.
    fn publish(&mut self, done: Done<()>, out: &mut Vec<u8>) -> Step {
        let Done { channel, call, .. } = done;
        let tag = self.confirms.get_mut(&channel).map(|last| {
            *last += 1;
            *last
        });
        self.stats.add_call();
        let ack = match self.hub.replay(&call) {
            Some(Replayed::Recorded(Reply::Amqp { wire })) => {
                Some(wire.to_bytes().is_ok_and(|bytes| !is_nack(&bytes)))
            }
            Some(Replayed::Answer(Answer::Publish { ack })) => Some(ack),
            Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
                return Step::Hangup { after_ms: fault.after_ms() };
            }
            _ => {
                self.stats.add_divergent();
                Some(false)
            }
        };
        if let (Some(tag), Some(ack)) = (tag, ack) {
            out.extend_from_slice(&confirm_frame(channel, tag, ack));
        }
        Step::Consumed(0)
    }
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        if !self.header_seen {
            if buf.len() < AMQP_HEADER.len() {
                return Ok(Step::More);
            }
            if buf[..AMQP_HEADER.len()] != AMQP_HEADER[..] {
                out.extend_from_slice(AMQP_HEADER);
                return Ok(Step::Close);
            }
            self.header_seen = true;
            Self::start(out);
            return Ok(Step::Consumed(AMQP_HEADER.len()));
        }
        let Some((frame, used)) = amqp_frame(buf)? else { return Ok(Step::More) };
        let step = match frame.kind {
            METHOD => self.client_method(frame.channel, frame.payload, out)?,
            HEADER => {
                let done = self.assembler.header(frame.channel, frame.payload, |_| ())?;
                done.map_or(Step::Consumed(0), |done| self.publish(done, out))
            }
            BODY => {
                let done = self.assembler.body(frame.channel, frame.payload)?;
                done.map_or(Step::Consumed(0), |done| self.publish(done, out))
            }
            HEARTBEAT => Step::Consumed(0),
            _ => return Err(ProxyError::Malformed("unknown amqp frame type")),
        };
        Ok(match step {
            Step::Consumed(_) => Step::Consumed(used),
            other => other,
        })
    }
}

impl Replayer {
    fn client_method(
        &mut self,
        channel: u16,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<Step, ProxyError> {
        let (class, method, args) = split_method(payload)?;
        if (class, method) == (60, 40) {
            self.assembler.method(channel, args)?;
            return Ok(Step::Consumed(0));
        }
        match self.method(channel, (class, method), args, out) {
            Err(ProxyError::Unsupported("amqp method")) => {
                // 540 NOT_IMPLEMENTED, naming the method that the client sent.
                let mut close = NOT_IMPLEMENTED.to_be_bytes().to_vec();
                close.extend_from_slice(&shortstr("NOT_IMPLEMENTED"));
                close.extend_from_slice(&[class.to_be_bytes(), method.to_be_bytes()].concat());
                out.extend_from_slice(&amqp_method(0, 10, 50, &close));
                Ok(Step::Close)
            }
            other => other,
        }
    }
}

/// Runs `skip` over the argument prefix, then reads the bit field. The reply goes out unless
/// the `no_wait` bit is set.
fn no_wait(
    args: &[u8],
    mask: u8,
    reply: u16,
    reply_args: Vec<u8>,
    skip: impl FnOnce(&mut Reader<'_>) -> Result<(), ProxyError>,
) -> Result<Option<(u16, Vec<u8>)>, ProxyError> {
    let mut r = reader(args);
    skip(&mut r)?;
    Ok((r.u8()? & mask == 0).then_some((reply, reply_args)))
}

fn shortstr(text: &str) -> Vec<u8> {
    let bytes = &text.as_bytes()[..text.len().min(255)];
    [&[u8::try_from(bytes.len()).unwrap_or(255)][..], bytes].concat()
}

fn longstr(bytes: &[u8]) -> Vec<u8> {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    [&len.to_be_bytes()[..], bytes].concat()
}
