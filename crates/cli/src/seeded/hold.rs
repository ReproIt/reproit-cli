//! Holds the calls of the target that were pending at the crash, so they
//! wait as in production (decisions 240 and 253). `seed::Holds` says how,
//! and this module starts and ends the holds on the seeded servers.

use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::seed::{Holds, MYSQL_HELD, POSTGRES_HELD};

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
    /// The earliest time when a hold that ends by itself can have ended.
    ends: Option<Instant>,
}

/// How long the holds that end by themselves last: a Redis pause `hold`, and
/// a MongoDB lock `hold` plus `grant`, the most time it can take to see the
/// lock granted (decision 360).
#[derive(Clone, Copy, Debug)]
pub struct Lasts {
    pub hold: Duration,
    pub grant: Duration,
}

impl Held {
    /// Starts each hold and waits until it is granted. On an error the started holds end again.
    pub fn start(
        servers: &Servers,
        database: &str,
        holds: &Holds,
        lasts: Lasts,
    ) -> Result<Held, CliError> {
        let mut held = Held::default();
        let added = held.add(servers, database, holds, lasts);
        added.inspect_err(|_| drop(held.release(servers)))?;
        Ok(held)
    }

    /// Whether a hold can have ended by itself at `at`. A call that it held
    /// can then have run, so a run decided at `at` proves nothing.
    pub fn ended_by(&self, at: Instant) -> bool {
        self.ends.is_some_and(|ends| ends <= at)
    }

    /// A hold that ends by itself starts no earlier than its command is sent.
    fn ends_after(&mut self, sent: Instant, lasts: Duration) {
        let ends = sent + lasts;
        self.ends = Some(self.ends.map_or(ends, |earlier| earlier.min(ends)));
    }

    fn add(
        &mut self,
        servers: &Servers,
        database: &str,
        holds: &Holds,
        lasts: Lasts,
    ) -> Result<(), CliError> {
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
            self.ends_after(Instant::now(), lasts.hold + lasts.grant);
            let mut child = command.spawn().map_err(io)?;
            // The script runs when its input ends.
            let head = super::shared::head(&command, Some(script.len())).unwrap_or_default();
            let stdin = child.stdin.take();
            let written = stdin.map(|mut s| s.write_all((head + script).as_bytes()));
            self.mongodb = Some(child);
            written.transpose().map_err(io)?;
            granted(|| mongo.script(MONGODB_HELD))?;
        }
        if let Some(pause) = &holds.redis {
            self.ends_after(Instant::now(), lasts.hold);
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
    /// A session that runs `script` and keeps its locks, once granted, until it is killed.
    fn hold(&self, database: &str, script: &str) -> Result<Child, CliError> {
        let (mut command, mysql) = self.client(Some(database))?;
        let held = if mysql { MYSQL_HELD } else { POSTGRES_HELD };
        let io = |e: std::io::Error| CliError::io("the session of the pending call", &e);
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = command.stderr(Stdio::null()).spawn().map_err(io)?;
        // The open input keeps the session and its locks.
        let first = super::shared::head(&command, None).unwrap_or_default();
        let stdin = child.stdin.as_mut();
        let written = stdin.map(|stdin| stdin.write_all((first + script).as_bytes()));
        let written = written.transpose().map_err(io);
        let result = written.and_then(|_| granted(|| self.sql(Some(database), held)));
        result.inspect_err(|_| drop((child.kill(), child.wait())))?;
        Ok(child)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held call can run once a hold that ends by itself ends, so a run
    /// decided at or after the earliest end proves nothing (decision 360).
    #[test]
    fn a_run_decided_after_the_earliest_end_of_a_hold_proves_nothing() {
        let sent = Instant::now();
        let mut held = Held::default();
        assert!(
            !held.ended_by(sent + Duration::from_hours(1)),
            "no hold ends by itself"
        );
        held.ends_after(sent, Duration::from_secs(64));
        held.ends_after(sent + Duration::from_secs(1), Duration::from_secs(4));
        let ends = sent + Duration::from_secs(5);
        assert!(!held.ended_by(sent + Duration::from_millis(4_999)));
        assert!(held.ended_by(ends));
        assert!(held.ended_by(ends + Duration::from_secs(1)));
    }
}
