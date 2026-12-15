//! Postgres replay. It has no upstream address at all: startup gets `AuthenticationOk` and the
//! recorded session parameters, and each round trip gets its recorded bytes, an encoded
//! `--answer`, or an `ErrorResponse` when replay has no reply (fail closed).

use std::sync::Arc;

use reproit_record::{Answer, Call, Reply};
use tokio::net::TcpStream;

use crate::pg_codec::{
    Backend, FrontendMsg, Startup, error_response, last_ready_status, parse_frontend, pg_frame,
    startup_frame,
};
use crate::pg_trip::{Trip, placeholder_count};
use crate::pump::{Direction, Step, pump};
use crate::{Hub, ProxyError, Replayed, Stats};

const DIVERGED: &str = "reproit: replay diverged, see the reproit output";
/// The length of a `ReadyForQuery` message: tag, length, status.
const READY_LEN: usize = 6;

pub(crate) async fn replay(
    client: TcpStream,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let (reader, writer) = client.into_split();
    let mut replayer = Replayer {
        hub,
        stats,
        started: false,
        trip: Trip::default(),
        msgs: Vec::new(),
        tx_status: b'I',
    };
    pump(reader, writer, Vec::new(), &mut replayer, None).await
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    started: bool,
    trip: Trip,
    /// The messages of the round trip in progress, which an answer is encoded for.
    msgs: Vec<FrontendMsg>,
    /// The transaction status of the last `ReadyForQuery` that replay sent.
    tx_status: u8,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        if !self.started {
            return self.startup(buf, out);
        }
        let parsed = pg_frame(buf).and_then(|frame| {
            frame.map(|(frame, used)| parse_frontend(&frame).map(|msg| (msg, used))).transpose()
        });
        let (mut msg, used) = match parsed {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(Step::More),
            Err(err) => {
                out.extend(error_response("08P01", &format!("reproit: {err}")));
                return Err(err);
            }
        };
        if msg == FrontendMsg::Terminate {
            return Ok(Step::Close);
        }
        if let Err(err) = self.trip.feed(&mut msg) {
            out.extend(error_response("XX000", &format!("reproit: {err}")));
            return Err(err);
        }
        let ends_trip = matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. });
        // asyncpg sends Parse, Describe, Flush, and waits for the description before it sends
        // Sync. Sync adds no step, so the call is already complete here.
        let flushed_prepare = msg == FrontendMsg::Flush && self.trip.is_prepare_only();
        self.msgs.push(msg);
        if ends_trip || flushed_prepare {
            self.answer(out, flushed_prepare);
        }
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    fn startup(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = startup_frame(buf)? else {
            return Ok(Step::More);
        };
        match packet {
            Startup::Ssl | Startup::GssEnc => out.push(b'N'),
            // A cancel has nothing to cancel: replies are immediate.
            Startup::Cancel(_) => return Ok(Step::Close),
            Startup::Message(_) => {
                self.started = true;
                out.extend(Backend::auth_ok());
                self.stats.add_call();
                let recorded = match self.hub.replay_setup(&Call::Postgres { steps: vec![] }) {
                    Some(Replayed::Recorded(Reply::Postgres { wire })) => wire.to_bytes().ok(),
                    _ => None,
                };
                out.extend(recorded.unwrap_or_else(default_session));
            }
        }
        Ok(Step::Consumed(used))
    }

    /// Answers the round trip. With `hold_ready` the client has not sent Sync yet, so the
    /// trailing `ReadyForQuery` is left out: the empty round trip of that Sync sends it.
    fn answer(&mut self, out: &mut Vec<u8>, hold_ready: bool) {
        let trip = self.trip.finish();
        let msgs = std::mem::take(&mut self.msgs);
        if trip.is_empty() {
            // Record mode does not record these (see `pg.rs`): the protocol fixes the reply.
            let fixed =
                AnswerRows { columns: &[], rows: &[], command: "", tx_status: self.tx_status };
            out.extend(encode_answer_rows(&msgs, &self.trip, &fixed));
            return;
        }
        self.stats.add_call();
        let reply = match self.hub.replay(&trip.call) {
            Some(Replayed::Recorded(Reply::Postgres { wire })) => wire.to_bytes().ok(),
            Some(Replayed::Answer(Answer::Rows { columns, rows, command })) => {
                Some(encode_answer_rows(
                    &msgs,
                    &self.trip,
                    &AnswerRows {
                        columns: &columns,
                        rows: &rows,
                        command: &command,
                        tx_status: self.tx_status,
                    },
                ))
            }
            Some(Replayed::Answer(Answer::PgError { code, message })) => {
                let mut bytes = error_response(&code, &message);
                bytes.extend(Backend::ready(self.tx_status));
                Some(bytes)
            }
            _ => None,
        };
        let mut bytes = reply.unwrap_or_else(|| {
            self.stats.add_divergent();
            let mut bytes = error_response("XX000", DIVERGED);
            bytes.extend(Backend::ready(self.tx_status));
            bytes
        });
        if let Some(status) = last_ready_status(&bytes) {
            self.tx_status = status;
            if hold_ready {
                bytes.truncate(bytes.len() - READY_LEN);
            }
        }
        out.extend(bytes);
    }
}

/// The rows of a Postgres `--answer`, with the transaction status for `ReadyForQuery`.
pub struct AnswerRows<'a> {
    pub columns: &'a [String],
    pub rows: &'a [Vec<Option<String>>],
    pub command: &'a str,
    pub tx_status: u8,
}

/// Encodes an answer as the reply to the actual messages of a round trip, so that a driver
/// gets one backend message for each message it sent.
#[must_use]
pub fn encode_answer_rows(msgs: &[FrontendMsg], trip: &Trip, answer: &AnswerRows<'_>) -> Vec<u8> {
    let describe = || {
        if answer.columns.is_empty() {
            crate::pg_codec::encode_msg(b'n', &[])
        } else {
            Backend::row_description(answer.columns)
        }
    };
    let rows = || {
        let mut out: Vec<u8> = answer.rows.iter().flat_map(|row| Backend::data_row(row)).collect();
        out.extend(Backend::command_complete(answer.command));
        out
    };
    let mut out = Vec::new();
    for msg in msgs {
        match msg {
            FrontendMsg::Parse { .. } => out.extend(crate::pg_codec::encode_msg(b'1', &[])),
            FrontendMsg::Bind { .. } => out.extend(crate::pg_codec::encode_msg(b'2', &[])),
            FrontendMsg::Close { .. } => out.extend(crate::pg_codec::encode_msg(b'3', &[])),
            FrontendMsg::Describe { kind: b'S', name } => {
                let sql = trip.statement_sql(name).unwrap_or_default();
                out.extend(Backend::parameter_description(placeholder_count(sql)));
                out.extend(describe());
            }
            FrontendMsg::Describe { .. } => out.extend(describe()),
            FrontendMsg::Execute { .. } => out.extend(rows()),
            FrontendMsg::Query { .. } => {
                if !answer.columns.is_empty() {
                    out.extend(describe());
                }
                out.extend(rows());
                out.extend(Backend::ready(answer.tx_status));
            }
            FrontendMsg::Sync => out.extend(Backend::ready(answer.tx_status)),
            FrontendMsg::Flush | FrontendMsg::Terminate => {}
        }
    }
    out
}

/// Session parameters for a replay that has no recorded startup.
fn default_session() -> Vec<u8> {
    let params = [
        ("server_version", "17.0"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("TimeZone", "UTC"),
    ];
    let mut out: Vec<u8> =
        params.iter().flat_map(|(name, value)| Backend::parameter_status(name, value)).collect();
    out.extend(Backend::backend_key(1, 1));
    out.extend(Backend::ready(b'I'));
    out
}
