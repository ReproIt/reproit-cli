//! The AMQP 0-9-1 proxy. Record relays every byte and captures each `Basic.Publish` made while
//! an HTTP request runs. With publisher confirms, the capture waits for the broker's Ack or Nack
//! of that delivery tag. Consumers, `Basic.Get`, returns, and transactions break the pairing, so
//! they make the connection fail open. The login in `Connection.StartOk` is never kept.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use reproit_record::{Body, Call, Protocol, Reply};
use tokio::net::TcpStream;

use crate::amqp_assemble::{Assembler, Done};
use crate::amqp_codec::{
    AMQP_HEADER, AmqpFrame, BODY, HEADER, HEARTBEAT, METHOD, Reader, amqp_frame, confirm_frame,
    split_method,
};
use crate::amqp_replay::Replayer;
use crate::pump::{Direction, Recorder, Step, pump_both, pump_replay};
use crate::{Attribution, Hub, Io, Mode, ProxyError, Stats, WireProxy, connect_server, lock};

/// Publishes that wait for a confirm on one connection. Over this the connection fails open.
const MAX_UNCONFIRMED: usize = 4096;

pub struct AmqpProxy {
    pub mode: Mode,
}

impl WireProxy for AmqpProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, tls } => {
                let server = connect_server(upstream, tls.as_deref(), &stats).await?;
                record(client, server, hub, stats).await
            }
            Mode::Replay => pump_replay(client, &mut Replayer::new(hub, stats)).await,
        }
    }
}

async fn record(
    client: TcpStream,
    server: Box<dyn Io>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let rec = Arc::new(Recorder::new(Protocol::Amqp, hub, stats));
    let shared = Arc::new(Shared { rec: Arc::clone(&rec), state: Mutex::new(State::default()) });
    let mut up = Client { shared: Arc::clone(&shared), header_seen: false };
    let mut down = Server { shared: Arc::clone(&shared) };
    let done =
        pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &rec).await;
    // Whatever still waits for a confirm will never get one.
    shared.release_all();
    done
}

/// Methods that break the one-publish-one-confirm pairing, or carry content that this proxy
/// does not follow.
fn breaks_pairing(class: u16, method: u16) -> bool {
    matches!((class, method), (60, 20 | 70 | 60 | 50) | (90, 10))
}

#[derive(Default)]
struct Confirm {
    /// The tag of the last publish. The first publish after `Confirm.Select` gets 1.
    last_tag: u64,
    pending: BTreeMap<u64, (Call, Attribution)>,
}

#[derive(Default)]
struct State {
    assembler: Assembler<Attribution>,
    confirms: HashMap<u16, Confirm>,
    unconfirmed: usize,
    /// Set when the connection failed open. No frame is recorded after it.
    dead: bool,
}

struct Shared {
    rec: Arc<Recorder>,
    state: Mutex<State>,
}

impl Shared {
    /// Gives back every attribution that has no reply to record. It runs at most once per
    /// attribution, because it empties the state.
    fn release_all(&self) {
        let attributions = {
            let mut state = lock(&self.state);
            state.dead = true;
            state.unconfirmed = 0;
            let mut found = state.assembler.take_all();
            for confirm in std::mem::take(&mut state.confirms).into_values() {
                found.extend(confirm.pending.into_values().map(|(_, attribution)| attribution));
            }
            found
        };
        for attribution in attributions {
            self.rec.unanswered(attribution);
        }
    }

    /// Runs `work`. An error releases everything, so a failed-open connection holds no call.
    fn guard(&self, work: impl FnOnce() -> Result<(), ProxyError>) -> Result<(), ProxyError> {
        let result = work();
        if result.is_err() {
            self.release_all();
        }
        result
    }

    fn client_frame(&self, frame: &AmqpFrame<'_>) -> Result<(), ProxyError> {
        let mut state = lock(&self.state);
        if state.dead {
            return Err(ProxyError::Unsupported("amqp connection failed open"));
        }
        let done = match frame.kind {
            METHOD => {
                let (class, method, args) = split_method(frame.payload)?;
                if breaks_pairing(class, method) {
                    return Err(ProxyError::Unsupported("amqp consumer or transaction"));
                }
                self.client_method(&mut state, frame.channel, (class, method), args)?;
                None
            }
            HEADER => state
                .assembler
                .header(frame.channel, frame.payload, |tag| self.rec.attribute(tag, false))?,
            BODY => state.assembler.body(frame.channel, frame.payload)?,
            _ => None,
        };
        let Some(done) = done else { return Ok(()) };
        let immediate = self.complete(&mut state, done)?;
        drop(state);
        if let Some((attribution, call)) = immediate {
            let empty = Reply::Amqp { wire: Body::default() };
            self.rec.record(attribution, call, empty, false);
        }
        Ok(())
    }

    fn client_method(
        &self,
        state: &mut State,
        channel: u16,
        (class, method): (u16, u16),
        args: &[u8],
    ) -> Result<(), ProxyError> {
        match (class, method) {
            (85, 10) => {
                state.confirms.entry(channel).or_default();
            }
            (60, 40) => state.assembler.method(channel, args)?,
            (20, 41) => self.close_channel(state, channel),
            _ => {}
        }
        Ok(())
    }

    /// A publish is complete. Without confirms it is returned to record at once, with them it
    /// waits for its tag.
    fn complete(
        &self,
        state: &mut State,
        done: Done<Attribution>,
    ) -> Result<Option<(Attribution, Call)>, ProxyError> {
        let Done { channel, call, extra: attribution } = done;
        let Some(confirm) = state.confirms.get_mut(&channel) else {
            return Ok(Some((attribution, call)));
        };
        if state.unconfirmed >= MAX_UNCONFIRMED {
            self.rec.unanswered(attribution);
            return Err(ProxyError::Unsupported("too many unconfirmed amqp publishes"));
        }
        confirm.last_tag += 1;
        confirm.pending.insert(confirm.last_tag, (call, attribution));
        state.unconfirmed += 1;
        Ok(None)
    }

    /// The channel closed, so its publishes never get a confirm.
    fn close_channel(&self, state: &mut State, channel: u16) {
        let mut gone: Vec<Attribution> = state.assembler.close(channel).into_iter().collect();
        if let Some(confirm) = state.confirms.remove(&channel) {
            state.unconfirmed -= confirm.pending.len();
            gone.extend(confirm.pending.into_values().map(|(_, attribution)| attribution));
        }
        for attribution in gone {
            self.rec.unanswered(attribution);
        }
    }

    fn server_frame(&self, frame: &AmqpFrame<'_>) -> Result<(), ProxyError> {
        if frame.kind != METHOD {
            return Ok(());
        }
        let (class, method, args) = split_method(frame.payload)?;
        if breaks_pairing(class, method) {
            return Err(ProxyError::Unsupported("amqp consumer or transaction"));
        }
        let mut state = lock(&self.state);
        if state.dead {
            return Err(ProxyError::Unsupported("amqp connection failed open"));
        }
        match (class, method) {
            (60, 80 | 120) => {
                let finished = Self::confirmed(&mut state, frame.channel, method == 80, args)?;
                drop(state);
                for (attribution, call, reply) in finished {
                    self.rec.record(attribution, call, reply, false);
                }
            }
            (20, 41) => self.close_channel(&mut state, frame.channel),
            _ => {}
        }
        Ok(())
    }

    /// Takes the publishes that an Ack or Nack covers, each with its own single-tag frame.
    fn confirmed(
        state: &mut State,
        channel: u16,
        ack: bool,
        args: &[u8],
    ) -> Result<Vec<(Attribution, Call, Reply)>, ProxyError> {
        let mut r = Reader::new(args);
        let tag = r.u64()?;
        let multiple = r.u8()? & 1 != 0;
        let Some(confirm) = state.confirms.get_mut(&channel) else { return Ok(Vec::new()) };
        let tags = if multiple {
            let rest = confirm.pending.split_off(&tag.saturating_add(1));
            std::mem::replace(&mut confirm.pending, rest)
        } else {
            BTreeMap::from_iter(confirm.pending.remove_entry(&tag))
        };
        state.unconfirmed -= tags.len();
        Ok(tags
            .into_iter()
            .map(|(tag, (call, attribution))| {
                let wire = Body::from_bytes(&confirm_frame(channel, tag, ack));
                (attribution, call, Reply::Amqp { wire })
            })
            .collect())
    }
}

struct Client {
    shared: Arc<Shared>,
    header_seen: bool,
}

impl Direction for Client {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        if !self.header_seen {
            if buf.len() < AMQP_HEADER.len() {
                return Ok(Step::More);
            }
            if buf[..AMQP_HEADER.len()] != AMQP_HEADER[..] {
                return Err(ProxyError::Unsupported("not AMQP 0-9-1"));
            }
            self.header_seen = true;
            out.extend_from_slice(AMQP_HEADER);
            return Ok(Step::Consumed(AMQP_HEADER.len()));
        }
        let Some((frame, used)) = amqp_frame(buf)? else { return Ok(Step::More) };
        // Heartbeats and the handshake carry nothing to record. StartOk, with its login, is
        // only relayed: no branch keeps its bytes.
        if frame.kind != HEARTBEAT {
            self.shared.guard(|| self.shared.client_frame(&frame))?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

struct Server {
    shared: Arc<Shared>,
}

impl Direction for Server {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = amqp_frame(buf)? else { return Ok(Step::More) };
        self.shared.guard(|| self.shared.server_frame(&frame))?;
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}
