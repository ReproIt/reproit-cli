//! Postgres replay. It has no upstream address at all: startup gets `AuthenticationOk` and the
//! recorded session parameters, and each round trip gets its recorded bytes, an encoded
//! `--answer`, or an `ErrorResponse` when replay has no reply (fail closed).

use std::collections::HashSet;
use std::sync::Arc;

use reproit_record::{Answer, Call, PgType, Reply};

use crate::pg::{SSL_REQUEST, answer_ssl};
use crate::pg_codec::{
    Backend, FrontendMsg, Startup, encode_msg, error_response, is_binary, last_ready_status,
    parse_frontend, pg_frame, startup_frame,
};
use crate::pg_columns;
use crate::pg_trip::Trip;
use crate::pg_tx;
use crate::pump::{Direction, Step, pump, read_frame};
use crate::tx_control::startup_sets_tx_defaults;
use crate::{Hub, Io, LoopbackTls, ProxyError, Replayed, Stats};

const DIVERGED: &str = "reproit: replay diverged, see the reproit output";
/// The length of a `ReadyForQuery` message: tag, length, status.
const READY_LEN: usize = 6;
/// The type that replay gives a parameter when the client declared none.
const TEXT_OID: u32 = 25;

pub(crate) async fn replay(
    mut client: Box<dyn Io>,
    client_tls: Option<&LoopbackTls>,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    // An app that turns TLS on in code asks for it first. All other bytes stay in `buf`.
    let is_ssl = |buf: &[u8]| {
        let ssl = buf.starts_with(&SSL_REQUEST);
        Ok((buf.len() >= SSL_REQUEST.len())
            .then_some((ssl, if ssl { SSL_REQUEST.len() } else { 0 })))
    };
    let ssl = read_frame(&mut client, &mut buf, is_ssl).await.map_err(std::io::Error::other)?;
    if ssl == Some(true) {
        client = answer_ssl(client, client_tls, &buf).await.map_err(std::io::Error::other)?;
    }
    let mut replayer = Replayer {
        hub,
        stats,
        started: false,
        trip: Trip::default(),
        msgs: Vec::new(),
        tx_status: b'I',
        guessed: HashSet::new(),
        failed: false,
    };
    let (reader, writer) = tokio::io::split(client);
    pump(reader, writer, buf, &mut replayer, None, None).await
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
    /// Statements whose parameter types replay guessed and that the app has not bound yet.
    guessed: HashSet<String>,
    /// A flushed round trip failed. As a server does, replay then skips to the next Sync.
    failed: bool,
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
        if matches!(msg, FrontendMsg::Hold(_)) {
            return Ok(Step::Consumed(used));
        }
        if let FrontendMsg::Bind { statement, .. } = &msg
            && self.guessed.remove(statement)
        {
            self.stats.guessed(false);
        }
        let ends_trip = matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. });
        // A Flush gets the answers to the messages before it, as from a server, and drivers wait
        // for them before Sync: asyncpg after Parse and Describe, a cursor after an Execute with
        // a row limit. Record cuts the round trip at the same Flush, and Sync adds no step.
        let flushed =
            msg == FrontendMsg::Flush && self.msgs.iter().any(FrontendMsg::answered_before_sync);
        self.msgs.push(msg);
        if (ends_trip || flushed)
            && let Some(after_ms) = self.answer(out, flushed)
        {
            return Ok(Step::Hangup { after_ms });
        }
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    /// Notes each statement that an encoded reply described with a guessed parameter type.
    fn note_guesses(&mut self, msgs: &[FrontendMsg]) {
        for msg in msgs {
            if let FrontendMsg::Describe { kind: b'S', name } = msg
                && self.trip.param_types(name).contains(&None)
                && self.guessed.insert(name.clone())
            {
                self.stats.guessed(true);
            }
        }
    }

    fn startup(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = startup_frame(buf)? else { return Ok(Step::More) };
        match packet {
            Startup::Ssl | Startup::GssEnc => out.push(b'N'),
            // A cancel has nothing to cancel: replies are immediate.
            Startup::Cancel(_) => return Ok(Step::Close),
            Startup::Message(packet) => {
                if startup_sets_tx_defaults(&packet) {
                    self.hub.tx_defaults_changed();
                }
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
    /// Returns the wait of an injected fault, which ends the connection with no reply.
    fn answer(&mut self, out: &mut Vec<u8>, hold_ready: bool) -> Option<u64> {
        let (trip, tx_status) = (self.trip.finish(), self.tx_status);
        let msgs = std::mem::take(&mut self.msgs);
        if hold_ready && self.failed {
            return None;
        }
        self.failed = false;
        let mut encoded = true;
        let reply = if trip.is_empty() {
            // Record mode does not record these (see `pg.rs`): the protocol fixes the reply.
            Some(no_statement_reply(&msgs, &self.trip, tx_status))
        } else {
            self.stats.add_call();
            match self.hub.replay_tagged(trip.tag.as_ref(), &trip.call) {
                Some(Replayed::Recorded(Reply::Postgres { wire })) => {
                    encoded = false;
                    wire.to_bytes().ok().map(|wire| pg_columns::fit(&wire, &msgs))
                }
                Some(Replayed::Answer(Answer::Rows { columns, types, rows, command })) => {
                    let (columns, types, rows) = (&columns, &types, &rows);
                    let sql = last_sql(&trip.call);
                    let (tx_status, command) = pg_tx::after_command(tx_status, &command, sql);
                    self.tx_status = tx_status;
                    let answer = AnswerRows { columns, types, rows, command: &command, tx_status };
                    encode_answer_rows(&msgs, &self.trip, &answer)
                }
                Some(Replayed::Answer(Answer::Fault { fault, .. })) => {
                    return Some(fault.after_ms());
                }
                Some(Replayed::Answer(Answer::PgError { code, message })) => {
                    let tx_status = pg_tx::after_error(tx_status);
                    self.tx_status = tx_status;
                    Some([error_response(&code, &message), Backend::ready(tx_status)].concat())
                }
                _ => None,
            }
        };
        if encoded {
            self.note_guesses(&msgs);
        }
        let mut bytes = reply.unwrap_or_else(|| {
            self.stats.add_divergent();
            [error_response("XX000", DIVERGED), Backend::ready(tx_status)].concat()
        });
        if let Some(status) = last_ready_status(&bytes) {
            self.tx_status = status;
            if hold_ready {
                bytes.truncate(bytes.len() - READY_LEN);
            }
        }
        self.failed = hold_ready && has_error(&bytes);
        out.extend(bytes);
        None
    }
}

/// The reply to a round trip without a statement: each blank query that runs gets
/// `EmptyQueryResponse`.
fn no_statement_reply(msgs: &[FrontendMsg], trip: &Trip, tx_status: u8) -> Vec<u8> {
    let empty = || encode_msg(b'I', &[]);
    let mut out = Vec::new();
    for msg in msgs {
        match msg {
            FrontendMsg::Parse { .. } => out.extend(encode_msg(b'1', &[])),
            FrontendMsg::Bind { .. } => out.extend(encode_msg(b'2', &[])),
            FrontendMsg::Close { .. } => out.extend(encode_msg(b'3', &[])),
            FrontendMsg::Describe { kind, name } => {
                if *kind == b'S' {
                    let types = trip.param_types(name).into_iter();
                    let oids: Vec<u32> = types.map(|oid| oid.unwrap_or(TEXT_OID)).collect();
                    out.extend(Backend::parameter_description(&oids));
                }
                out.extend(encode_msg(b'n', &[]));
            }
            FrontendMsg::Execute { .. } => out.extend(empty()),
            FrontendMsg::Query { .. } => {
                out.extend(empty());
                out.extend(Backend::ready(tx_status));
            }
            FrontendMsg::Sync => out.extend(Backend::ready(tx_status)),
            FrontendMsg::Flush | FrontendMsg::Terminate | FrontendMsg::Hold(_) => {}
        }
    }
    out
}

/// True when a reply holds an `ErrorResponse`.
fn has_error(mut wire: &[u8]) -> bool {
    while let Ok(Some((frame, used))) = pg_frame(wire) {
        if frame.tag == b'E' {
            return true;
        }
        wire = &wire[used..];
    }
    false
}

/// The SQL of the last statement of a round trip, which decides its transaction status.
fn last_sql(call: &Call) -> &str {
    match call {
        Call::Postgres { steps } => steps.last().map_or("", |step| step.sql.as_str()),
        _ => "",
    }
}

/// The rows of a Postgres `--answer`, with the transaction status for `ReadyForQuery`.
pub(crate) struct AnswerRows<'a> {
    pub columns: &'a [String],
    pub types: &'a [PgType],
    pub rows: &'a [Vec<Option<String>>],
    pub command: &'a str,
    pub tx_status: u8,
}

/// Encodes an answer as the reply to the actual messages of a round trip, so that a driver
/// gets one backend message for each message it sent. Columns go in the formats that the Bind
/// of the round trip asks for. `None` when a cell does not encode, which replay treats as a
/// divergence.
pub(crate) fn encode_answer_rows(
    msgs: &[FrontendMsg],
    trip: &Trip,
    answer: &AnswerRows<'_>,
) -> Option<Vec<u8>> {
    let describe = |binary: &[bool]| {
        if answer.columns.is_empty() {
            encode_msg(b'n', &[])
        } else {
            Backend::typed_row_description(answer.columns, answer.types, binary)
        }
    };
    // A Describe of a statement comes before any Bind, so its formats are text (all zero).
    let mut binary: &[bool] = &[];
    let mut out = Vec::new();
    for msg in msgs {
        match msg {
            FrontendMsg::Parse { .. } => out.extend(encode_msg(b'1', &[])),
            FrontendMsg::Bind { binary: formats, .. } => {
                binary = formats;
                out.extend(encode_msg(b'2', &[]));
            }
            FrontendMsg::Close { .. } => out.extend(encode_msg(b'3', &[])),
            FrontendMsg::Describe { kind: b'S', name } => {
                // The types the client declared, as a server keeps them. The rest are a guess.
                let types = trip.param_types(name).into_iter();
                let oids: Vec<u32> = types.map(|oid| oid.unwrap_or(TEXT_OID)).collect();
                out.extend(Backend::parameter_description(&oids));
                out.extend(describe(&[]));
            }
            FrontendMsg::Describe { .. } => out.extend(describe(binary)),
            FrontendMsg::Execute { .. } => out.extend(data_rows(answer, binary)?),
            FrontendMsg::Query { .. } => {
                if !answer.columns.is_empty() {
                    out.extend(describe(&[]));
                }
                out.extend(data_rows(answer, &[])?);
                out.extend(Backend::ready(answer.tx_status));
            }
            FrontendMsg::Sync => out.extend(Backend::ready(answer.tx_status)),
            FrontendMsg::Flush | FrontendMsg::Terminate | FrontendMsg::Hold(_) => {}
        }
    }
    Some(out)
}

/// The `DataRow` messages and the `CommandComplete` of an answer.
fn data_rows(answer: &AnswerRows<'_>, binary: &[bool]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for row in answer.rows {
        let cells = row.iter().enumerate().map(|(i, cell)| match cell {
            None => Some(None),
            Some(text) if is_binary(binary, i) => {
                binary_cell(answer.types.get(i).copied()?, text).map(Some)
            }
            Some(text) => Some(Some(text.as_bytes().to_vec())),
        });
        out.extend(Backend::data_row(&cells.collect::<Option<Vec<_>>>()?));
    }
    out.extend(Backend::command_complete(answer.command));
    Some(out)
}

/// The binary form of a cell from its text form, which `Answer::parse` made from a JSON value
/// of the same type.
fn binary_cell(ty: PgType, text: &str) -> Option<Vec<u8>> {
    Some(match ty {
        PgType::Int4 => text.parse::<i32>().ok()?.to_be_bytes().to_vec(),
        PgType::Int8 => text.parse::<i64>().ok()?.to_be_bytes().to_vec(),
        PgType::Float8 => text.parse::<f64>().ok()?.to_be_bytes().to_vec(),
        PgType::Bool => vec![u8::from(text == "t")],
        PgType::Text => text.as_bytes().to_vec(),
        // The binary jsonb format is a version byte (1), then the JSON text.
        PgType::Jsonb => [&[1], text.as_bytes()].concat(),
        PgType::Timestamptz => reproit_record::timestamptz_micros(text)?.to_be_bytes().to_vec(),
        PgType::Timestamp => reproit_record::timestamp_micros(text)?.to_be_bytes().to_vec(),
        PgType::Numeric => binary_numeric(text)?,
    })
}

/// The binary `numeric` of a decimal that `Answer::parse` checked: digit count, weight (in
/// base-10000 digits), sign, display scale, then the base-10000 digits without zeros at
/// either end.
fn binary_numeric(text: &str) -> Option<Vec<u8>> {
    const NAN: u16 = 0xC000;
    let header = |n: u16, weight: i16, sign: u16, scale: u16| {
        [n.to_be_bytes(), weight.to_be_bytes(), sign.to_be_bytes(), scale.to_be_bytes()].concat()
    };
    if text == "NaN" {
        return Some(header(0, 0, NAN, 0));
    }
    let negative = text.starts_with('-');
    let digits = text.trim_start_matches(['-', '+']);
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    let scale = u16::try_from(frac.len()).ok()?;
    // Pad both parts to whole groups of 4 digits, so the decimal point falls between groups.
    let int_pad = (4 - int.len() % 4) % 4;
    let frac_pad = (4 - frac.len() % 4) % 4;
    let all = format!("{}{int}{frac}{}", "0".repeat(int_pad), "0".repeat(frac_pad));
    let groups: Vec<u16> = all
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).ok()?.parse().ok())
        .collect::<Option<_>>()?;
    let int_groups = i16::try_from((int.len() + int_pad) / 4).ok()?;
    let lead = groups.iter().take_while(|g| **g == 0).count();
    let trail = groups.iter().rev().take_while(|g| **g == 0).count();
    if lead == groups.len() {
        return Some(header(0, 0, 0, scale));
    }
    let kept = &groups[lead..groups.len() - trail];
    let weight = int_groups - 1 - i16::try_from(lead).ok()?;
    let sign = if negative { 0x4000 } else { 0 };
    let mut out = header(u16::try_from(kept.len()).ok()?, weight, sign, scale);
    out.extend(kept.iter().flat_map(|g| g.to_be_bytes()));
    Some(out)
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
