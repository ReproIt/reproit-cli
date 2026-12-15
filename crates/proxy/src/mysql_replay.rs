//! MySQL replay with no upstream socket. Any credentials get OK, and each command gets its
//! recorded reply, or an ERR packet (fail closed). Statement IDs are the recorded ones.

use std::collections::HashMap;
use std::sync::Arc;

use reproit_record::{Call, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::mysql::greeting_call;
use crate::mysql_codec::{
    Command, MAX_STATEMENTS, Statement, command_call, err_packet, mysql_command, mysql_packet,
    ok_packet, prepare_ok, replay_greeting,
};
use crate::pump::{Direction, Step, pump};
use crate::{Hub, ProxyError, Replayed, Stats};

pub(crate) async fn replay(
    client: TcpStream,
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let (reader, mut writer) = client.into_split();
    let mut replayer = Replayer { hub, stats, authed: false, stmts: HashMap::new() };
    // The server speaks first.
    let greeting = replayer.lookup(&greeting_call()).unwrap_or_else(replay_greeting);
    writer.write_all(&greeting).await?;
    pump(reader, writer, Vec::new(), &mut replayer, None).await
}

struct Replayer {
    hub: Arc<dyn Hub>,
    stats: Arc<Stats>,
    authed: bool,
    stmts: HashMap<u32, Statement>,
}

impl Direction for Replayer {
    fn step(&mut self, buf: &[u8], out: &mut Vec<u8>) -> Result<Step, ProxyError> {
        let Some((packet, used)) = mysql_packet(buf)? else { return Ok(Step::More) };
        if !self.authed {
            // Any credentials pass: replay has no server to check them against.
            self.authed = true;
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
                let reply = self.lookup(&call).unwrap_or_else(|| self.diverged());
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
    fn lookup(&self, call: &Call) -> Option<Vec<u8>> {
        self.stats.add_call();
        match self.hub.replay(call) {
            Some(Replayed::Recorded(Reply::Mysql { wire })) => wire.to_bytes().ok(),
            _ => None,
        }
    }

    fn diverged(&self) -> Vec<u8> {
        self.stats.add_divergent();
        err_packet(1, "reproit replay diverged, see the reproit output")
    }
}
