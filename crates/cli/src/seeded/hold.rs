//! Holds the calls of the target that were pending at the crash, so they
//! wait as in production (decisions 240 and 253). `seed::Holds` says how,
//! and this module starts and ends the holds on the seeded servers.

use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::seed::{Holds, MYSQL_HELD, POSTGRES_HELD};
use reproit_record::System;

use super::{CliError, READY_TIMEOUT, Servers};

/// A Redis or MongoDB hold ends by itself this long after the wait of
/// replay, so the held call never answers before the run ends as the crash.
pub const MARGIN: Duration = Duration::from_secs(3);
const MONGODB_HELD: &str = "print(db.currentOp({ \"command.sleep\": { $exists: true }, \
                            waitingForLock: false }).inprog.length);";
const MONGODB_RELEASE: &str = "for (const op of db.currentOp({ \"command.sleep\": { $exists: \
                               true } }).inprog) db.killOp(op.opid);";

/// The holds of one run that are in force.
#[derive(Debug, Default)]
pub struct Held {
    sql: Option<Child>,
    mongodb: Option<Child>,
    redis: bool,
}

impl Held {
    /// Starts each hold and waits until the server has granted it. On an
    /// error the holds that started end again.
    pub fn start(servers: &Servers, database: &str, holds: &Holds) -> Result<Held, CliError> {
        let mut held = Held::default();
        match held.add(servers, database, holds) {
            Ok(()) => Ok(held),
            Err(error) => {
                let _ = held.release(servers);
                Err(error)
            }
        }
    }

    fn add(&mut self, servers: &Servers, database: &str, holds: &Holds) -> Result<(), CliError> {
        if let Some(script) = &holds.sql {
            self.sql = Some(servers.hold(database, script)?);
        }
        // Redis and MongoDB holds end by themselves, so they start last.
        if let Some(script) = &holds.mongodb {
            let mongo = servers.mongodb.as_ref();
            let mongo = mongo.ok_or_else(|| CliError::Replay("no seeded MongoDB".into()))?;
            let mut command = Command::new(&mongo.shell[0]);
            command.args(&mongo.shell[1..]).stdin(Stdio::piped());
            command.stdout(Stdio::null()).stderr(Stdio::null());
            let mut child = command.spawn().map_err(|e| CliError::io("mongosh", &e))?;
            // The script runs when its input ends.
            let written = child
                .stdin
                .take()
                .map(|mut s| s.write_all(script.as_bytes()));
            self.mongodb = Some(child);
            written
                .transpose()
                .map_err(|e| CliError::io("mongosh", &e))?;
            granted(|| mongo.script(MONGODB_HELD))?;
        }
        if let Some(pause) = &holds.redis {
            servers.redis(pause)?;
            self.redis = true;
        }
        Ok(())
    }

    /// Ends the holds. A Redis that pauses every client answers `CLIENT
    /// UNPAUSE` only when its pause ends, `MARGIN` after the wait of replay.
    pub fn release(&mut self, servers: &Servers) -> Result<(), CliError> {
        let end = |mut child: Child| {
            let _ = child.kill();
            let _ = child.wait();
        };
        if let Some(child) = self.sql.take() {
            end(child);
        }
        let mut result = Ok(());
        if let Some(child) = self.mongodb.take() {
            end(child);
            let mongo = servers.mongodb.as_ref();
            result = mongo.map_or(Ok(()), |mongo| mongo.script(MONGODB_RELEASE).map(drop));
        }
        if std::mem::take(&mut self.redis) {
            result = result.and(servers.redis("CLIENT UNPAUSE\n"));
        }
        result
    }
}

/// Waits until `held` prints 1, at most `READY_TIMEOUT`.
fn granted(held: impl Fn() -> Result<String, CliError>) -> Result<(), CliError> {
    let started = Instant::now();
    while started.elapsed() <= READY_TIMEOUT {
        if held()?.trim() == "1" {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let reason = "the lock that holds the pending call was not granted";
    Err(CliError::Replay(reason.into()))
}

impl Servers {
    /// A session that runs `script` and keeps its locks until it is killed,
    /// once the server has granted them.
    fn hold(&self, database: &str, script: &str) -> Result<Child, CliError> {
        let mut command = Command::new(&self.sql_command[0]);
        command.args(&self.sql_command[1..]);
        let held = if self.system == System::Mysql {
            command.arg(database);
            MYSQL_HELD
        } else {
            command.args(["-U", "reproit", "-d", database, "-X", "-q"]);
            POSTGRES_HELD
        };
        let io = |e: std::io::Error| CliError::io("the session of the pending call", &e);
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = command.stderr(Stdio::null()).spawn().map_err(io)?;
        // The open input keeps the session and its locks.
        let written = child
            .stdin
            .as_mut()
            .map(|stdin| stdin.write_all(script.as_bytes()));
        let result = match written.transpose() {
            Ok(_) => granted(|| self.sql(Some(database), held)),
            Err(error) => Err(io(error)),
        };
        if let Err(error) = result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }
}
