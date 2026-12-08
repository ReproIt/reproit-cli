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
        let added = held.add(servers, database, holds);
        added.inspect_err(|_| drop(held.release(servers)))?;
        Ok(held)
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
            let io = |e: std::io::Error| CliError::io("mongosh", &e);
            let mut child = command.spawn().map_err(io)?;
            // The script runs when its input ends.
            let stdin = child.stdin.take();
            let written = stdin.map(|mut s| s.write_all(script.as_bytes()));
            self.mongodb = Some(child);
            written.transpose().map_err(io)?;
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
        let end = |mut child: Child| drop((child.kill(), child.wait()));
        self.sql.take().into_iter().for_each(end);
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
        let sql = self.sql_server()?;
        let mut command = Command::new(&sql.command[0]);
        command.args(&sql.command[1..]);
        let held = if sql.system == System::Mysql {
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
        let stdin = child.stdin.as_mut();
        let written = stdin.map(|stdin| stdin.write_all(script.as_bytes()));
        let written = written.transpose().map_err(io);
        let result = written.and_then(|_| granted(|| self.sql(Some(database), held)));
        result.inspect_err(|_| drop((child.kill(), child.wait())))?;
        Ok(child)
    }
}
