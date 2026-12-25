//! The NATS proxy. It captures outbound publishes only: a `PUB` or `HPUB` the app makes. A
//! publish with no reply subject is recorded at once, because NATS answers it with nothing. A
//! publish with one (a request, or a `JetStream` publish) is recorded when the server sends the
//! `MSG` or `HMSG` for that reply subject. Anything that would break this pairing, such as a
//! consumer subscription or in-band TLS, makes the connection fail open.
//!
//! Replay is the server: it sends `INFO`, answers `PING`, and answers each publish from the hub.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use reproit_record::{Answer, Body, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::nats_codec::{
    ClientFrame, Publish, ServerFrame, encode_delivery, no_responders, parse_client, parse_server,
    subject_matches,
};
use crate::pump::{Direction, Recorder, Step, pump_both, pump_replay};
use crate::{
    Attribution, Hub, Io, Mode, ProxyError, Replayed, Stats, WireProxy, connect_server, lock,
};

/// Request publishes that wait for a reply. Over this the connection fails open.
const MAX_PENDING: usize = 4096;
/// Inbox subscriptions that replay remembers.
const MAX_INBOXES: usize = 1024;
/// Request and `JetStream` publish replies use inbox subjects, so a consumer is any other SUB.
const INBOX_PREFIX: &str = "_INBOX.";
const UNKNOWN_OP: &[u8] = b"-ERR 'Unknown Protocol Operation'\r\n";
const DIVERGED: &[u8] = b"-ERR 'reproit replay diverged'\r\n";
/// The body of a replayed `JetStream` publish ack.
const ACK_PAYLOAD: &[u8] = b"{\"stream\":\"reproit\",\"seq\":1}";

pub struct NatsProxy {
    pub mode: Mode,
}

impl WireProxy for NatsProxy {
    async fn handle(
        self: Arc<Self>,
        mut client: TcpStream,
        hub: Arc<dyn Hub>,
        stats: Arc<Stats>,
    ) -> std::io::Result<()> {
        match &self.mode {
            Mode::Record { upstream, tls } => {
                let server = connect_server(upstream, tls.as_deref(), &stats).await?;
                record(client, server, hub, stats).await
            }
            Mode::Replay => {
                let port = client.local_addr()?.port();
                client.write_all(info_line(port).as_bytes()).await?;
                let mut replayer = Replayer::new(hub, stats);
                pump_replay(client, &mut replayer).await
            }
        }
    }
}

fn info_line(port: u16) -> String {
    format!(
        "INFO {{\"server_id\":\"reproit\",\"server_name\":\"reproit\",\"version\":\"2.10.0\",\
         \"proto\":1,\"headers\":true,\"max_payload\":1048576,\"host\":\"127.0.0.1\",\
         \"port\":{port}}}\r\n"
    )
}

/// What both directions of a recorded connection share.
struct Shared {
    rec: Recorder,
    /// Request publishes by reply subject, until the server's reply or the end of the connection.
    pending: Mutex<HashMap<String, (reproit_record::Call, Attribution)>>,
}

impl Shared {
    /// Ends every call that still waits, once each. Called when a direction fails open and when
    /// the connection ends, so a hub that waits for open calls does not wait for ever.
    fn release_all(&self) {
        let drained: Vec<_> = lock(&self.pending).drain().collect();
        for (_, (_, attribution)) in drained {
            self.rec.unanswered(attribution);
        }
    }
}

async fn record(
    client: TcpStream,
    server: Box<dyn Io>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let rec = Recorder::new(reproit_record::Protocol::Nats, hub, stats);
    let shared = Arc::new(Shared { rec, pending: Mutex::new(HashMap::new()) });
    let (mut up, mut down) = (Publishes(Arc::clone(&shared)), Replies(Arc::clone(&shared)));
    let done =
        pump_both(client, server, (Vec::new(), Vec::new()), (&mut up, &mut down), &shared.rec)
            .await;
    shared.release_all();
    done
}

struct Publishes(Arc<Shared>);

impl Direction for Publishes {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let step = self.relay(buf, out);
        if step.is_err() {
            self.0.release_all();
        }
        step
    }
}

impl Publishes {
    fn relay(&self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = parse_client(buf)? else { return Ok(Step::More) };
        match frame {
            ClientFrame::Sub { subject, .. } if !subject.starts_with(INBOX_PREFIX) => {
                return Err(ProxyError::Unsupported("NATS subscription to a consumer subject"));
            }
            ClientFrame::Pub(publish) => self.capture(&publish)?,
            _ => {}
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }

    fn capture(&self, publish: &Publish) -> Result<(), ProxyError> {
        let shared = &self.0;
        if let Some(reply_to) = &publish.reply_to {
            let pending = lock(&shared.pending);
            if pending.len() >= MAX_PENDING || pending.contains_key(reply_to) {
                return Err(ProxyError::Unsupported("too many NATS requests in flight"));
            }
        }
        let attribution = shared.rec.attribute(publish.op_tag().as_ref(), false);
        let call = publish.call();
        match &publish.reply_to {
            None => {
                let reply = Reply::Nats { wire: Body::default() };
                shared.rec.record(attribution, call, reply, false);
            }
            Some(reply_to) => {
                lock(&shared.pending).insert(reply_to.clone(), (call, attribution));
            }
        }
        Ok(())
    }
}

struct Replies(Arc<Shared>);

impl Direction for Replies {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let step = self.relay(buf, out);
        if step.is_err() {
            self.0.release_all();
        }
        step
    }
}

impl Replies {
    fn relay(&self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((frame, used)) = parse_server(buf)? else { return Ok(Step::More) };
        match frame {
            // The app upgrades to TLS in band, which the proxy cannot read.
            ServerFrame::Info { tls_required: true } => {
                return Err(ProxyError::Unsupported("NATS server requires TLS"));
            }
            ServerFrame::Msg(delivery) => {
                let found = lock(&self.0.pending).remove(&delivery.subject);
                if let Some((call, attribution)) = found {
                    let reply = Reply::Nats { wire: Body::from_bytes(&buf[..used]) };
                    self.0.rec.record(attribution, call, reply, false);
                }
            }
            _ => {}
        }
        out.extend_from_slice(&buf[..used]);
        Ok(Step::Consumed(used))
    }
}

/// What replay decided for one publish.
enum Verdict {
    /// The reply bytes recorded in production.
    Recorded(Vec<u8>),
    Ack,
    Refused,
    Diverged,
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    verbose: bool,
    /// Inbox subscriptions as (sid, subject pattern).
    inboxes: Vec<(String, String)>,
}

impl Replayer {
    fn new(hub: Arc<dyn Hub>, stats: Arc<Stats>) -> Self {
        Self { hub, stats, verbose: false, inboxes: Vec::new() }
    }

    fn ok(&self, out: &mut Vec<u8>) {
        if self.verbose {
            out.extend_from_slice(b"+OK\r\n");
        }
    }

    fn inbox_sid(&self, reply_to: &str) -> Option<&str> {
        let found = self.inboxes.iter().find(|(_, pattern)| subject_matches(pattern, reply_to));
        found.map(|(sid, _)| sid.as_str())
    }

    fn subscribe(&mut self, subject: String, sid: String) -> Result<(), ProxyError> {
        if !subject.starts_with(INBOX_PREFIX) {
            return Ok(());
        }
        if self.inboxes.len() >= MAX_INBOXES {
            return Err(ProxyError::Unsupported("too many NATS inbox subscriptions"));
        }
        self.inboxes.push((sid, subject));
        Ok(())
    }

    fn verdict(&self, publish: &Publish) -> Result<Verdict, u64> {
        self.stats.add_call();
        Ok(match self.hub.replay(&publish.call()) {
            Some(Replayed::Recorded(Reply::Nats { wire })) => match wire.to_bytes() {
                Ok(bytes) => Verdict::Recorded(bytes),
                Err(_) => Verdict::Diverged,
            },
            Some(Replayed::Answer(Answer::Fault { fault, .. })) => return Err(fault.after_ms()),
            Some(Replayed::Answer(Answer::Publish { ack: true })) => Verdict::Ack,
            Some(Replayed::Answer(Answer::Publish { ack: false })) => Verdict::Refused,
            _ => Verdict::Diverged,
        })
    }

    /// Writes the answer to a publish. A fault returns the wait before the hangup.
    fn publish(&self, publish: &Publish, out: &mut Vec<u8>) -> Option<u64> {
        let verdict = match self.verdict(publish) {
            Ok(verdict) => verdict,
            Err(after_ms) => return Some(after_ms),
        };
        if matches!(verdict, Verdict::Diverged) {
            self.stats.add_divergent();
        }
        match &publish.reply_to {
            None => match verdict {
                Verdict::Refused => out.extend_from_slice(
                    format!("-ERR 'Permissions Violation for Publish to {}'\r\n", publish.subject)
                        .as_bytes(),
                ),
                Verdict::Diverged => out.extend_from_slice(DIVERGED),
                Verdict::Recorded(_) | Verdict::Ack => self.ok(out),
            },
            Some(reply_to) => {
                if let Some(sid) = self.inbox_sid(reply_to) {
                    out.extend(self.request_reply(verdict, reply_to, sid));
                }
            }
        }
        None
    }

    fn request_reply(&self, verdict: Verdict, reply_to: &str, sid: &str) -> Vec<u8> {
        match verdict {
            Verdict::Ack => encode_delivery(reply_to, sid, None, b"", ACK_PAYLOAD),
            Verdict::Recorded(wire) => {
                if let Ok(Some((ServerFrame::Msg(msg), _))) = parse_server(&wire) {
                    encode_delivery(reply_to, sid, None, &msg.header_block, &msg.payload)
                } else {
                    // The recorded reply is not a message, so replay has nothing to send back.
                    self.stats.add_divergent();
                    no_responders(reply_to, sid)
                }
            }
            Verdict::Refused | Verdict::Diverged => no_responders(reply_to, sid),
        }
    }
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let (frame, used) = match parse_client(buf) {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(Step::More),
            Err(err) => {
                out.extend_from_slice(UNKNOWN_OP);
                return Err(err);
            }
        };
        match frame {
            ClientFrame::Connect { verbose } => {
                self.verbose = verbose;
                self.ok(out);
            }
            ClientFrame::Ping => out.extend_from_slice(b"PONG\r\n"),
            ClientFrame::Pong => {}
            ClientFrame::Sub { subject, sid } => {
                if let Err(err) = self.subscribe(subject, sid) {
                    out.extend_from_slice(b"-ERR 'Maximum Subscriptions Exceeded'\r\n");
                    return Err(err);
                }
                self.ok(out);
            }
            ClientFrame::Unsub { sid, limited } => {
                if !limited {
                    self.inboxes.retain(|(have, _)| *have != sid);
                }
                self.ok(out);
            }
            ClientFrame::Pub(publish) => {
                if let Some(after_ms) = self.publish(&publish, out) {
                    return Ok(Step::Hangup { after_ms });
                }
            }
        }
        Ok(Step::Consumed(used))
    }
}
