//! MySQL replay with no upstream socket. Any credentials get OK, and each command gets its
//! recorded reply, or an ERR packet (fail closed). Statement IDs are the recorded ones.

use std::collections::HashMap;
use std::sync::Arc;

use reproit_record::{Answer, Call, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::mysql::greeting_call;
use crate::mysql_answer::{encode_answer, in_trans_after};
use crate::mysql_codec::{
    CLIENT_DEPRECATE_EOF, Command, MAX_STATEMENTS, Statement, client_caps, command_call,
    err_packet, mysql_command, mysql_packet, ok_packet, prepare_ok, replay_greeting,
};
use crate::pump::{Direction, Step, pump_replay};
use crate::{Hub, ProxyError, Replayed, Stats};

pub(crate) async fn replay(
    mut client: TcpStream,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let mut replayer = Replayer {
        hub,
        stats,
        authed: false,
        stmts: HashMap::new(),
        deprecate_eof: false,
        // Far from the IDs that a real server gives, which recorded replies hold.
        next_stmt: 0x4000_0000,
        in_trans: false,
    };
    // The server speaks first.
    let greeting = replayer.hub.replay_setup(&greeting_call());
    let greeting = replayer.reply(greeting, false).unwrap_or_else(replay_greeting);
    client.write_all(&greeting).await?;
    pump_replay(client, &mut replayer).await
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    authed: bool,
    stmts: HashMap<u32, Statement>,
    /// The client set `CLIENT_DEPRECATE_EOF`, which it does only when the greeting has it.
    deprecate_eof: bool,
    next_stmt: u32,
    /// Whether a replayed `BEGIN` opened a transaction that has not ended.
    in_trans: bool,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = mysql_packet(buf)? else { return Ok(Step::More) };
        if !self.authed {
            // Any credentials pass: replay has no server to check them against.
            self.authed = true;
            self.deprecate_eof = client_caps(&packet.payload) & CLIENT_DEPRECATE_EOF != 0;
            out.extend(ok_packet(packet.seq.wrapping_add(1)));
            return Ok(Step::Consumed(used));
        }
        let command = mysql_command(&packet.payload)
            .inspect_err(|err| out.extend(err_packet(1, &format!("reproit: {err}"))))?;
        out.extend(match (command, command_call(command, &packet.payload, &mut self.stmts)) {
            (Command::Quit, _) => return Ok(Step::Close),
            (Command::Close(_), _) => Vec::new(),
            // An execute of a statement that replay never prepared.
            (_, Err(_)) => self.diverged(),
            (_, Ok((None, ..))) => ok_packet(1),
            (_, Ok((Some(call), ..))) => {
                let replayed = self.hub.replay(&call);
                if let Some(Replayed::Answer(Answer::Fault { fault, .. })) = &replayed {
                    return Ok(Step::Hangup { after_ms: fault.after_ms() });
                }
                let binary = matches!(command, Command::Execute(_));
                // Recorded replies carry their own status, but an answer after a recorded BEGIN
                // must still report the open transaction, so every executed statement counts.
                if let Call::Mysql { sql, execute: true, .. } = &call {
                    self.in_trans = in_trans_after(self.in_trans, sql);
                }
                let reply = self.reply(replayed, binary).unwrap_or_else(|| self.diverged());
                // A prepare reply gives the ID that the app's executes use.
                if let (Call::Mysql { sql, execute: false, .. }, Ok((id, _, param_count))) =
                    (call, prepare_ok(reply.get(4..).unwrap_or_default()))
                    && self.stmts.len() < MAX_STATEMENTS
                {
                    self.stmts.insert(id, Statement { sql, param_count, ..Statement::default() });
                }
                reply
            }
        });
        Ok(Step::Consumed(used))
    }
}

impl Replayer {
    /// The recorded bytes or the encoded answer. `binary` is for the rows of an execute.
    fn reply(&mut self, replayed: Option<Replayed>, binary: bool) -> Option<Vec<u8>> {
        self.stats.add_call();
        match replayed? {
            Replayed::Recorded(Reply::Mysql { wire }) => wire.to_bytes().ok(),
            Replayed::Answer(answer) => {
                self.next_stmt = self.next_stmt.wrapping_add(1);
                encode_answer(&answer, binary, self.deprecate_eof, self.next_stmt, self.in_trans)
            }
            Replayed::Recorded(_) => None,
        }
    }

    fn diverged(&self) -> Vec<u8> {
        self.stats.add_divergent();
        err_packet(1, "reproit replay diverged, see the reproit output")
    }
}
