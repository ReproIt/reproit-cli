//! The Kafka proxy. One call is one `Produce` request with its reply frame. Record pairs
//! requests and replies through a FIFO, since a broker answers in request order. The proxy
//! also caps the versions in the `ApiVersions` reply and points every broker of a `Metadata`
//! reply at itself, so a client cannot go around it. Consumer, group, and auth APIs, newer
//! versions, and compressed batches make the connection fail open.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use reproit_record::{Answer, Body, Call, Protocol, Reply};
use tokio::net::TcpStream;

use crate::kafka_codec::{
    API_API_VERSIONS, API_INIT_PRODUCER_ID, API_METADATA, API_PRODUCE, RequestHeader, frame,
    with_size,
};
use crate::kafka_meta::{
    MAX_INIT_PRODUCER_ID, MAX_METADATA, cap_api_versions, parse_metadata_topics, rewrite_metadata,
    synth_api_versions, synth_init_producer_id, synth_metadata,
};
use crate::kafka_produce::{
    CORRUPT_MESSAGE, MAX_PRODUCE, MIN_PRODUCE, PartitionResult, encode_produce_response,
    parse_produce, parse_produce_response, produce_tag,
};
use crate::pump::{Direction, Recorder, Step, pump_both, pump_replay};
use crate::{
    Attribution, Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_server, lock,
};

/// Requests that wait for a reply on one connection. A client with more is relayed unrecorded.
const MAX_PENDING: usize = 4096;
/// Fetch and the consumer-group and auth APIs. They need more than one request and reply per
/// call, so the connection is relayed without recording.
const FAIL_OPEN_APIS: [i16; 9] = [1, 8, 9, 11, 12, 13, 14, 17, 36];

pub struct KafkaProxy {
    pub mode: Mode,
}

impl WireProxy for KafkaProxy {
    async fn handle(
        self: Arc<Self>,
        client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        let local = client.local_addr()?;
        match &self.mode {
            Mode::Record { upstream, tls } => {
                let server = connect_server(upstream, tls.as_deref(), &stats).await?;
                record(client, server, hub, stats, local).await
            }
            Mode::Replay => pump_replay(client, &mut Replayer { hub, stats, local }).await,
        }
    }
}

async fn record(
    client: TcpStream,
    server: Box<dyn Io>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    local: SocketAddr,
) -> std::io::Result<()> {
    let shared = Arc::new(Shared {
        rec: Recorder::new(Protocol::Kafka, hub, stats),
        local,
        pending: Mutex::new(VecDeque::new()),
    });
    let mut up = Requests { shared: Arc::clone(&shared) };
    let mut down = Replies { shared: Arc::clone(&shared) };
    pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &shared.rec).await
}

/// A request that waits for its reply.
struct Inflight {
    api_key: i16,
    version: i16,
    correlation_id: i32,
    /// Only a Produce is a call. The other requests keep their place in the order.
    call: Option<(Call, Attribution)>,
}

/// The state of both directions. The Recorder's own FIFO holds calls only, but a reply needs to
/// know which API it answers, so the proxy keeps its own queue.
struct Shared {
    rec: Recorder,
    local: SocketAddr,
    pending: Mutex<VecDeque<Inflight>>,
}

impl Shared {
    fn push(&self, entry: Inflight) -> Result<(), ProxyError> {
        let mut pending = lock(&self.pending);
        if pending.len() >= MAX_PENDING {
            if let Some((_, attribution)) = entry.call {
                self.rec.unanswered(attribution);
            }
            return Err(ProxyError::Unsupported("too many pipelined requests"));
        }
        pending.push_back(entry);
        Ok(())
    }

    fn front(&self) -> Option<(i16, i16, i32)> {
        let pending = lock(&self.pending);
        pending.front().map(|entry| (entry.api_key, entry.version, entry.correlation_id))
    }

    fn pop(&self) -> Option<Inflight> {
        lock(&self.pending).pop_front()
    }
}

impl Drop for Shared {
    /// A call with no reply (the app closed first, or the proxy relayed the reply raw) still
    /// ends, so an operation that waits for its calls does not wait for this one.
    fn drop(&mut self) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, attribution) in pending.into_iter().filter_map(|entry| entry.call) {
            self.rec.unanswered(attribution);
        }
    }
}

struct Requests {
    shared: Arc<Shared>,
}

impl Requests {
    /// Records a Produce at once when it expects no reply (`acks` 0). Otherwise it returns the
    /// request, to wait for its reply.
    fn produce(&self, head: &RequestHeader, body: &[u8]) -> Result<Option<Inflight>, ProxyError> {
        if !(MIN_PRODUCE..=MAX_PRODUCE).contains(&head.version) {
            return Err(ProxyError::Unsupported("kafka produce version"));
        }
        let request = parse_produce(&body[head.body_at..])?;
        let tag = produce_tag(&request.records);
        let call = Call::Kafka { records: request.records };
        let attribution = self.shared.rec.attribute(tag.as_ref(), false);
        if request.acks == 0 {
            let reply = Reply::Kafka { version: head.version, wire: Body::default() };
            self.shared.rec.record(attribution, call, reply, false);
            return Ok(None);
        }
        Ok(Some(inflight(head, Some((call, attribution)))))
    }
}

fn inflight(head: &RequestHeader, call: Option<(Call, Attribution)>) -> Inflight {
    Inflight {
        api_key: head.api_key,
        version: head.version,
        correlation_id: head.correlation_id,
        call,
    }
}

impl Direction for Requests {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((body, used)) = frame(buf)? else { return Ok(Step::More) };
        let head = RequestHeader::parse(body)?;
        let entry = match head.api_key {
            API_PRODUCE => self.produce(&head, body)?,
            API_METADATA if head.version > MAX_METADATA => {
                return Err(ProxyError::Unsupported("kafka metadata version"));
            }
            key if FAIL_OPEN_APIS.contains(&key) => {
                return Err(ProxyError::Unsupported("kafka consumer or auth api"));
            }
            _ => Some(inflight(&head, None)),
        };
        if let Some(entry) = entry {
            self.shared.push(entry)?;
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

struct Replies {
    shared: Arc<Shared>,
}

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((body, used)) = frame(buf)? else { return Ok(Step::More) };
        let Some((api_key, version, correlation_id)) = self.shared.front() else {
            return Err(ProxyError::Unsupported("a reply with no pending request"));
        };
        if body.first_chunk::<4>().map(|id| i32::from_be_bytes(*id)) != Some(correlation_id) {
            return Err(ProxyError::Malformed("reply out of order"));
        }
        match api_key {
            API_API_VERSIONS => {
                let mut capped = body.to_vec();
                cap_api_versions(&mut capped, version)?;
                out.extend_from_slice(&with_size(&capped));
            }
            API_METADATA => {
                let (host, port) = (self.shared.local.ip().to_string(), self.shared.local.port());
                out.extend_from_slice(&rewrite_metadata(body, version, &host, i32::from(port))?);
            }
            _ => out.extend_from_slice(&buf[..used]),
        }
        let entry = self.shared.pop();
        if let Some((call, attribution)) = entry.and_then(|entry| entry.call) {
            let reply = Reply::Kafka { version, wire: Body::from_bytes(&buf[..used]) };
            self.shared.rec.record(attribution, call, reply, false);
        }
        Ok(Step::Consumed(used))
    }
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    local: SocketAddr,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((body, used)) = frame(buf)? else { return Ok(Step::More) };
        let head = RequestHeader::parse(body)?;
        let (id, version) = (head.correlation_id, head.version);
        let in_range = |max: i16| (0..=max).contains(&version);
        match head.api_key {
            API_API_VERSIONS if version >= 0 => out.extend(synth_api_versions(id, version)),
            API_INIT_PRODUCER_ID if in_range(MAX_INIT_PRODUCER_ID) => {
                out.extend(synth_init_producer_id(id));
            }
            API_METADATA if in_range(MAX_METADATA) => {
                let topics = parse_metadata_topics(&body[head.body_at..], version)?;
                let host = self.local.ip().to_string();
                let at = (host.as_str(), i32::from(self.local.port()));
                out.extend(synth_metadata(id, version, &topics.unwrap_or_default(), at));
            }
            API_PRODUCE if (MIN_PRODUCE..=MAX_PRODUCE).contains(&version) => {
                if let Some(fault) = self.produce(&head, body, out)? {
                    return Ok(fault);
                }
            }
            _ => return Err(ProxyError::Unsupported("kafka request in replay")),
        }
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    /// Answers a Produce. A `Some` result is a fault: the connection hangs up.
    fn produce(
        &self,
        head: &RequestHeader,
        body: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<Option<Step>, ProxyError> {
        let request = parse_produce(&body[head.body_at..])?;
        self.stats.add_call();
        let call = Call::Kafka { records: request.records };
        // The results of the partitions in order, and what a partition past them gets.
        let (results, fallback): (Vec<PartitionResult>, PartitionResult) =
            match self.hub.replay(&call) {
                Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
                    return Ok(Some(Step::Hangup { after_ms: fault.after_ms() }));
                }
                Some(Replayed::Answer(Answer::Publish { ack })) => {
                    (Vec::new(), (if ack { 0 } else { CORRUPT_MESSAGE }, 0))
                }
                Some(Replayed::Recorded(Reply::Kafka { version, wire })) => {
                    recorded_results(version, &wire)
                }
                _ => {
                    self.stats.add_divergent();
                    (Vec::new(), (CORRUPT_MESSAGE, 0))
                }
            };
        // `acks` 0 gets no reply, as from a real broker.
        if request.acks != 0 {
            let reply = encode_produce_response(
                head.correlation_id,
                head.version,
                &request.topics,
                &results,
                fallback,
            );
            out.extend_from_slice(&reply);
        }
        Ok(None)
    }
}

/// The partition results of a recorded reply. A recording with none (`acks` 0) gives none, and
/// a recording that does not parse refuses the publish.
fn recorded_results(version: i16, wire: &Body) -> (Vec<PartitionResult>, PartitionResult) {
    let parsed =
        wire.to_bytes().map_err(|_| ProxyError::Malformed("recorded reply")).and_then(|bytes| {
            match frame(&bytes)? {
                Some((body, _)) => parse_produce_response(body, version),
                None if bytes.is_empty() => Ok(Vec::new()),
                None => Err(ProxyError::Malformed("short recorded reply")),
            }
        });
    parsed.map_or_else(|_| (Vec::new(), (CORRUPT_MESSAGE, 0)), |results| (results, (0, 0)))
}
