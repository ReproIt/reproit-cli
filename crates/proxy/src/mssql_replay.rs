//! SQL Server replay with no upstream socket. PRELOGIN answers without TLS and without MARS,
//! LOGIN7 gets a made-up `LOGINACK` for any credentials, and each request gets its recorded
//! token stream, an encoded answer, or an `ERROR` (fail closed).

use std::sync::Arc;

use reproit_record::{Answer, Call, MssqlKind, Reply};
use tokio::net::TcpStream;

use crate::mssql::{login_call, warn};
use crate::mssql_answer::{Context, encode_answer};
use crate::mssql_codec::{
    ATTENTION, DEFAULT_PACKET, LOGIN7, Login7, PRELOGIN, Prelogin, RESPONSE, RPC, SQL_BATCH,
    TRANSACTION_MANAGER, encode_message, mssql_message,
};
use crate::mssql_prepared::{Handles, Statement, add_handle, unprepared};
use crate::mssql_request::{Prepared, Request, parse_request};
use crate::mssql_tokens::{
    DONE_ATTN, DONE_ERROR, DONE_FINAL, done, error, login_reply, recorded_login,
};
use crate::pump::{Direction, Step, pump_replay};
use crate::{Hub, ProxyError, Replayed, Stats};

const DIVERGED: &str = "reproit replay diverged, see the reproit output";
/// `RAISERROR` without a number, which drivers show as a plain `SqlException`.
const USER_ERROR: u32 = 50_000;

pub(crate) async fn replay(
    client: TcpStream,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut replayer = Replayer {
        hub,
        stats,
        stage: Stage::Prelogin,
        packet_len: DEFAULT_PACKET,
        txn: 0,
        column_encryption: false,
        handles: Handles::default(),
        last_handle: 0,
    };
    pump_replay(client, &mut replayer).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Prelogin,
    Login,
    Ready,
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    stage: Stage,
    /// The packet size that the client asked for in LOGIN7, which replies stay within.
    packet_len: usize,
    /// The descriptor of the open transaction, which a recorded `BEGIN` answer hands out.
    txn: u64,
    /// Set when the recorded login acknowledged column encryption, which changes `COLMETADATA`.
    column_encryption: bool,
    /// The statements that this replay process prepared.
    handles: Handles,
    last_handle: i32,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((message, used)) = mssql_message(buf).inspect_err(refuse)? else {
            return Ok(Step::More);
        };
        match (self.stage, message.kind) {
            (Stage::Prelogin, PRELOGIN) => {
                let wants = Prelogin::parse(&message.payload).ok().and_then(|p| p.encryption());
                if matches!(wants, Some(1 | 3)) {
                    warn("the app asked for TLS, so it will refuse the reply: set Encrypt=False");
                }
                let reply = Prelogin::replay_response().encode();
                out.extend(encode_message(RESPONSE, &reply, DEFAULT_PACKET, 0));
                self.stage = Stage::Login;
            }
            (Stage::Login, LOGIN7) => {
                let login = Login7::parse(&message.payload).inspect_err(refuse)?;
                if login.multi_round {
                    return Err(ProxyError::Unsupported("mssql SSPI or federated login"))
                        .inspect_err(refuse);
                }
                out.extend(self.login_reply(&login));
                self.stage = Stage::Ready;
            }
            (Stage::Ready, ATTENTION) => {
                out.extend(encode_message(RESPONSE, &done(DONE_ATTN, 0, 0), self.packet_len, 0));
            }
            (Stage::Ready, SQL_BATCH | RPC | TRANSACTION_MANAGER) => {
                let request = parse_request(message.kind, &message.payload).inspect_err(refuse)?;
                match self.answer(request) {
                    Ok(tokens) => out.extend(encode_message(RESPONSE, &tokens, self.packet_len, 0)),
                    Err(after_ms) => return Ok(Step::Hangup { after_ms }),
                }
            }
            _ => {
                return Err(ProxyError::Unsupported("mssql message out of order"))
                    .inspect_err(refuse);
            }
        }
        Ok(Step::Consumed(used))
    }
}

/// The reply to a request that the capture cannot answer.
fn diverged() -> Vec<u8> {
    [error(USER_ERROR, DIVERGED), done(DONE_ERROR | DONE_FINAL, 0, 0)].concat()
}

fn refuse(err: &ProxyError) {
    warn(&format!("replay closes the connection: {err}"));
}

impl Replayer {
    fn login_reply(&mut self, login: &Login7) -> Vec<u8> {
        let size = usize::try_from(login.packet_size).unwrap_or(DEFAULT_PACKET);
        self.packet_len = if size == 0 { DEFAULT_PACKET } else { size.clamp(512, 32_767) };
        let recorded = match self.hub.replay_setup(&login_call()) {
            Some(Replayed::Recorded(Reply::Mssql { wire })) => wire.to_bytes().ok(),
            _ => None,
        };
        // A recorded reply goes back as it was, with the packet size that it set.
        if let Some((tokens, size, found)) = recorded.and_then(|tokens| {
            let found = recorded_login(&tokens);
            found.packet_size.map(|size| (tokens, size, found))
        }) {
            self.packet_len = size.clamp(512, 32_767);
            self.column_encryption = found.column_encryption;
            return encode_message(RESPONSE, &tokens, self.packet_len, 0);
        }
        let packet = u32::try_from(self.packet_len).unwrap_or(4096);
        let tokens = login_reply(&login.database, packet, login.tds_version);
        encode_message(RESPONSE, &tokens, self.packet_len, 0)
    }

    /// The tokens for `request`, or the milliseconds to wait before a fault.
    fn answer(&mut self, mut request: Request) -> Result<Vec<u8>, u64> {
        if let Some(handles) = unprepared(&request) {
            for handle in handles {
                self.handles.remove(handle);
            }
            return Ok(done(DONE_FINAL, 0, 0));
        }
        if let Err(err) = self.handles.resolve(&mut request) {
            refuse(&err);
            self.stats.add_divergent();
            return Ok(diverged());
        }
        let mut tokens = self.reply(&request.call)?;
        if let Some(Prepared::Prepare { old }) = request.prepared {
            self.handles.remove(old);
            self.last_handle += 1;
            let kept = Statement::of(&request)
                .map_or(Ok(()), |statement| self.handles.insert(self.last_handle, statement));
            match kept {
                Ok(()) => add_handle(&mut tokens, self.last_handle),
                Err(err) => refuse(&err),
            }
        }
        Ok(tokens)
    }

    /// The tokens for `call`, or the milliseconds to wait before a fault closes the connection.
    fn reply(&mut self, call: &Call) -> Result<Vec<u8>, u64> {
        self.stats.add_call();
        let verb = match call {
            Call::Mssql { kind: MssqlKind::Transaction, sql, .. } => sql.split(' ').next(),
            _ => None,
        };
        let rpc = matches!(call, Call::Mssql { kind: MssqlKind::Executesql | MssqlKind::Rpc, .. });
        let tokens = match self.hub.replay(call) {
            Some(Replayed::Recorded(Reply::Mssql { wire })) => wire.to_bytes().ok(),
            Some(Replayed::Answer(Answer::Fault { fault, .. })) => return Err(fault.after_ms()),
            Some(Replayed::Answer(answer)) => {
                if verb == Some("begin") {
                    self.txn += 1;
                }
                encode_answer(
                    &answer,
                    &Context {
                        verb,
                        txn: self.txn,
                        rpc,
                        column_encryption: self.column_encryption,
                    },
                )
            }
            _ => None,
        };
        Ok(tokens.unwrap_or_else(|| {
            self.stats.add_divergent();
            diverged()
        }))
    }
}
