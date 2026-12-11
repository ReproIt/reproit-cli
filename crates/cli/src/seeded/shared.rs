//! Shared seeded servers (decision 349). A container start is slow on Docker
//! Desktop (MySQL about 22 s on Windows), so a seeded run leases a server
//! that runs on instead of starting its own. A shared SQL server holds a slot
//! of databases for each run at a time. A shared Redis or MongoDB serves one
//! run at a time, because their holds and names are server-wide. A slot is a
//! file lock, so the system frees the slot of a killed run.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use super::reach::{self, Daemon};
use reproit_record::System;

use super::{CliError, READY_TIMEOUT, Servers, output};

/// A shared server stops itself after this long with no command of a CLI.
pub const IDLE: Duration = Duration::from_mins(15);
/// Runs at once on one shared SQL server, each in its own databases.
pub const SQL_SLOTS: usize = 32;
/// Shared Redis or MongoDB servers of one kind. A run that finds each busy
/// waits for one, at most `WAIT`, and never starts its own (decision 350).
pub const POOL: usize = 8;
/// How long a run waits for a slot of a full pool.
pub const WAIT: Duration = Duration::from_mins(5);
/// Each command of the CLI in a container writes this file, and the watcher
/// of the server removes it. The watcher counts the checks with no file.
pub(super) const USED: &str = "/tmp/reproit-used";
/// The last output line of a command made by `exec` that succeeded.
pub const DONE: &str = "reproit-exec-done";
/// The label of a shared container: the key of its kind.
pub const LABEL: &str = "reproit.seeded.shared";
const FOLDER: &str = "reproit-seeded-s-";
/// A check that found the shared SQL server ready writes this file in its socket folder, so
/// later checks do not read the whole log again. A new start removes the folder.
pub const READY: &str = "ready";

/// The lease of one slot of a shared server. Dropping it frees the slot.
#[derive(Debug)]
pub struct Lease {
    pub name: String,
    /// The folder of the server's locks and, on the `Mount` route, its sockets.
    pub dir: PathBuf,
    pub slot: usize,
    _lock: File,
}

impl Lease {
    /// The lock of another slot when no run holds it: the run of its
    /// databases ended. Held while this run removes them.
    pub fn ended(&self, slot: usize) -> Result<Option<File>, CliError> {
        locked(&self.dir.join(format!("slot-{slot}")), false)
    }

    /// The folder of the server's socket folders, new at each start.
    pub fn sockets(&self) -> PathBuf {
        self.dir.join("sock")
    }
}

/// A slot of a shared server of `kind`, which is the image, its options, and
/// the route: a server of another kind is never reused. `start` starts the
/// server with its name and the lease when none runs. `None` when each slot
/// of each of `servers` was in use for `wait`.
pub fn lease(
    daemon: &Daemon,
    kind: &str,
    (servers, slots): (usize, usize),
    wait: Duration,
    start: &mut dyn FnMut(&str, &Lease) -> Result<(), CliError>,
) -> Result<Option<Lease>, CliError> {
    let (key, waited) = (key(kind, daemon), std::time::Instant::now());
    loop {
        for index in 0..servers {
            let dir = std::env::temp_dir().join(format!("{FOLDER}{key}-{index}"));
            let made = std::fs::create_dir_all(&dir);
            made.map_err(|e| CliError::io("shared seeded folder", &e))?;
            let mut free = None;
            for slot in 0..slots {
                free = locked(&dir.join(format!("slot-{slot}")), false)?.map(|lock| (slot, lock));
                if free.is_some() {
                    break;
                }
            }
            let Some((slot, lock)) = free else { continue };
            let name = format!("reproit-seeded-{key}-{index}");
            let lease = Lease {
                name,
                dir,
                slot,
                _lock: lock,
            };
            // One run starts the server. The next one waits here, then finds it.
            let _start = locked(&lease.dir.join("start"), true)?;
            let started = lease.dir.join("started");
            // A folder that a cleaner removed lost the sockets of the server.
            if !(started.exists() && daemon.running(&lease.name)) {
                let _ = std::fs::remove_file(&started);
                let rm = ["rm", "-f", "-v", lease.name.as_str()];
                let _ = output(Command::new(daemon.tool).args(rm), "", "rm");
                let _ = std::fs::remove_dir_all(lease.sockets());
                start(&lease.name, &lease)?;
                File::create(&started).map_err(|e| CliError::io("shared seeded folder", &e))?;
            }
            return Ok(Some(lease));
        }
        if waited.elapsed() >= wait {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Starts a container: its name, its socket folder, its labels, and the image.
pub type Launch<'a> = dyn Fn(&str, &Path, Vec<String>, &[String]) -> Result<(), CliError> + 'a;

/// The name, the socket folder, and the lease of a container of `kind`: a
/// leased shared server when `share`, which `launch` starts with the idle
/// watcher, else `own` in `dir`, which the caller starts. A full pool is an
/// error after `WAIT`.
pub fn place(
    daemon: &Daemon,
    (share, kind, pool): (bool, &str, (usize, usize)),
    (own, dir, suffix): (String, &Path, &str),
    image: &[&str],
    launch: &Launch,
) -> Result<(String, PathBuf, Option<Lease>), CliError> {
    let start = &mut |name: &str, lease: &Lease| {
        let image = watched(image, IDLE);
        launch(name, &lease.sockets().join(suffix), labels(lease), &image)
    };
    let lease = if share {
        let slots = pool.0 * pool.1;
        let busy = format!("all {slots} shared seeded {suffix} slots were in use for {WAIT:?}");
        let busy = CliError::Replay(format!("{busy}: run fewer seeded checks at once"));
        Some(lease(daemon, kind, pool, WAIT, start)?.ok_or(busy)?)
    } else {
        None
    };
    Ok(match lease {
        Some(lease) => (
            lease.name.clone(),
            lease.sockets().join(suffix),
            Some(lease),
        ),
        None => (own, dir.join(suffix), None),
    })
}

/// `image` as owned arguments.
pub fn strings(image: &[&str]) -> Vec<String> {
    image.iter().map(|arg| (*arg).to_owned()).collect()
}

/// The labels of a shared container: no PID, so the sweep of ended runs keeps it.
pub fn labels(lease: &Lease) -> Vec<String> {
    let key = lease.name.trim_start_matches("reproit-seeded-");
    let mut labels = reach::labels();
    labels.splice(0..2, ["--label".to_owned(), format!("{LABEL}={key}")]);
    labels
}

/// The image and its arguments, run by a shell that first starts the idle
/// watcher. The image's entrypoint runs the shell as it is, and the shell
/// then runs the entrypoint with the arguments, as without the watcher.
/// Idle time counts from the last use, plus the ready limit before the first use.
pub fn watched(image: &[&str], idle: Duration) -> Vec<String> {
    let step = (idle.as_secs() / 15).max(1);
    let count = idle.as_secs().div_ceil(step);
    let unused = READY_TIMEOUT.as_secs() / step;
    // TERM ends MySQL, Redis, and MongoDB. INT is the fast stop of Postgres,
    // whose TERM waits for its sessions.
    let script = format!(
        "(n=-{unused}; while sleep {step}; do if rm {USED} 2>/dev/null; then n=0; else n=$((n+1)); \
         [ $n -lt {count} ] || {{ kill -INT 1; kill 1; }}; fi; done) & \
         exec docker-entrypoint.sh \"$@\""
    );
    let head = [image[0], "sh", "-c", &script, "sh"].map(str::to_owned);
    head.into_iter().chain(strings(&image[1..])).collect()
}

/// The prefix of a command in `container`, which marks the server as in use.
/// Its input starts with a line (`head`): `-` streams the rest to the command,
/// else the byte count of a script that the command reads from a file. Under
/// load, `docker exec` lost the output of a command whose input had ended
/// (decision 350), so the CLI keeps the input open until the output ends, and
/// the output of a command that succeeds ends with `DONE`.
pub fn exec(tool: &str, container: &str) -> Vec<String> {
    let mark = format!(
        ": > {USED}; read -r n; [ \"$n\" != - ] || exec \"$@\"; f=$(mktemp) && head -c \"$n\" \
         > \"$f\" && \"$@\" < \"$f\"; s=$?; rm -f \"$f\"; [ $s -ne 0 ] || echo {DONE}; exit $s"
    );
    [tool, "exec", "-i", container, "sh", "-c", &mark, "sh"]
        .map(str::to_owned)
        .into()
}

/// The start lock of the stopped shared server with the label `key`, when no
/// run holds a slot of it or starts it. The sweep removes one only under this
/// lock: a sweep that removed one that a lease started again took its name.
pub fn idle(key: &str) -> Option<File> {
    let dir = std::env::temp_dir().join(format!("{FOLDER}{key}"));
    std::fs::create_dir_all(&dir).ok()?;
    let start = locked(&dir.join("start"), false).ok().flatten()?;
    // A slot that another run holds cannot be locked here.
    let held = |slot: std::fs::DirEntry| {
        slot.file_name().to_string_lossy().starts_with("slot-")
            && !locked(&slot.path(), false).is_ok_and(|lock| lock.is_some())
    };
    let mut slots = std::fs::read_dir(&dir).ok()?.flatten();
    (!slots.any(held)).then_some(start)
}

/// The first input line of a command made by `exec`: the byte count of a
/// script, or `-` to stream. `None` for another command.
pub fn head(command: &Command, script: Option<usize>) -> Option<String> {
    let exec = command
        .get_args()
        .any(|arg| arg.to_string_lossy().contains(DONE));
    exec.then(|| script.map_or_else(|| "-\n".to_owned(), |bytes| format!("{bytes}\n")))
}

/// A short hash of the kind, the endpoint, the host, the user, and the
/// temporary folder. Other daemons, hosts, and users never share a server, and
/// a server never runs without the folder of its locks.
fn key(kind: &str, daemon: &Daemon) -> String {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME"));
    let user = user.unwrap_or_default();
    let host = reach::labels().get(3).cloned().unwrap_or_default();
    let temp = std::env::temp_dir().display().to_string();
    let all = [kind, &daemon.endpoint, &host, &user, &temp].join("\n");
    hex::encode(&Sha256::digest(all.as_bytes())[..6])
}

/// The lock of `path`, or `None` when another process holds it and `wait` is false.
fn locked(path: &Path, wait: bool) -> Result<Option<File>, CliError> {
    let io = |e: std::io::Error| CliError::io("shared seeded lock", &e);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path);
    let file = file.map_err(io)?;
    if wait {
        return file.lock().map(|()| Some(file)).map_err(io);
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(io(error)),
    }
}

/// What the ready check of a leased server read, so that `clean` needs no
/// command of its own: the slots that hold databases, and that Redis is
/// empty. Each `docker exec` costs about 290 ms on Docker Desktop for Windows
/// (decision 355).
#[derive(Debug, Default)]
pub struct Probed {
    slots: Option<String>,
    redis_clean: bool,
    /// The unique indexes of MongoDB that the check after a run read.
    pub unique: String,
}

/// Empties a shared Redis: what an ended run paused, loaded, and wrote.
const REDIS_CLEAN: &str = "CLIENT UNPAUSE\nSCRIPT FLUSH\nFUNCTION FLUSH\nFLUSHALL\n";

impl Servers {
    /// The name of a database of this run: in its slot on a shared server.
    pub(super) fn named(&self, base: &str) -> String {
        let lease = self.sql.as_ref().and_then(|sql| sql.lease.as_ref());
        lease.map_or(base.to_owned(), |lease| format!("s{}_{base}", lease.slot))
    }

    /// The ready check of the SQL server: on a leased server, the list of the
    /// slots that hold databases, which only a ready server gives.
    pub(super) fn probe_sql(&self) -> Result<(), CliError> {
        if self.sql.as_ref().is_none_or(|sql| sql.lease.is_none()) {
            return self.sql(None, "SELECT 1;").map(drop);
        }
        let listed = self.sql(None, self.slots_query())?;
        self.probed.borrow_mut().slots = Some(listed);
        Ok(())
    }

    /// The ready check of Redis: on a leased server, the clean of what ended runs left.
    pub(super) fn probe_redis(&self) -> Result<(), CliError> {
        let leased = self
            .redis
            .as_ref()
            .is_some_and(|redis| redis.lease.is_some());
        self.redis(if leased { REDIS_CLEAN } else { "PING\n" })?;
        self.probed.borrow_mut().redis_clean = leased;
        Ok(())
    }

    fn slots_query(&self) -> &'static str {
        let mysql = matches!(&self.sql, Some(sql) if sql.system == System::Mysql);
        if mysql { MYSQL_SLOTS } else { POSTGRES_SLOTS }
    }

    /// Removes what ended runs left on the leased servers: the databases of
    /// this slot and of each slot that no run holds, and all of Redis.
    pub(super) fn clean(&self) -> Result<(), CliError> {
        if let Some(lease) = self.sql.as_ref().and_then(|sql| sql.lease.as_ref()) {
            let probed = self.probed.borrow_mut().slots.take();
            let listed = probed.map_or_else(|| self.sql(None, self.slots_query()), Ok)?;
            let slots = listed
                .lines()
                .filter_map(|line| line.trim().strip_prefix('s'));
            let (mut ended, mut locks) = (Vec::new(), Vec::new());
            for slot in slots.filter_map(|slot| slot.parse::<usize>().ok()) {
                let lock = if slot == lease.slot {
                    None
                } else {
                    lease.ended(slot)?
                };
                if slot == lease.slot || lock.is_some() {
                    ended.push(slot);
                }
                locks.extend(lock);
            }
            if !ended.is_empty() {
                self.drop_slots(&ended)?;
            }
        }
        match &self.redis {
            Some(redis) if redis.lease.is_some() && !self.probed.borrow().redis_clean => {
                self.redis(REDIS_CLEAN)
            }
            _ => Ok(()),
        }
    }

    /// Drops this run's databases and empties its Redis, then frees the slots.
    pub(super) fn release(&mut self) {
        if let Some(lease) = self.sql.as_mut().and_then(|sql| sql.lease.take()) {
            let _ = self.drop_slots(&[lease.slot]);
        }
        if let Some(_lease) = self.redis.as_mut().and_then(|redis| redis.lease.take()) {
            let _ = self.redis(REDIS_CLEAN);
        }
    }

    /// Ends the sessions in the databases of `slots`, as a hold that a killed
    /// CLI left, then drops the databases.
    fn drop_slots(&self, slots: &[usize]) -> Result<(), CliError> {
        let list: Vec<String> = slots.iter().map(usize::to_string).collect();
        let pattern = format!("^s({})_", list.join("|"));
        let mysql = matches!(&self.sql, Some(sql) if sql.system == System::Mysql);
        if !mysql {
            return self
                .sql(None, &POSTGRES_DROP.replace("PATTERN", &pattern))
                .map(drop);
        }
        let script = self.sql(None, &MYSQL_DROP.replace("PATTERN", &pattern))?;
        // A session that ended after the list is no error.
        self.sql_with(None, &["--force"], &script).map(drop)
    }
}

/// The slots that hold databases, as `s<n>`.
const POSTGRES_SLOTS: &str = "SELECT DISTINCT substring(datname from '^s[0-9]+') FROM \
                              pg_database WHERE datname ~ '^s[0-9]+_';";
const MYSQL_SLOTS: &str = "SELECT DISTINCT REGEXP_SUBSTR(SCHEMA_NAME, '^s[0-9]+') FROM \
                           information_schema.SCHEMATA WHERE SCHEMA_NAME REGEXP '^s[0-9]+_';";
const POSTGRES_DROP: &str = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE \
                             datname ~ 'PATTERN' AND pid <> pg_backend_pid();\n\
                             SELECT format('DROP DATABASE %I', datname) FROM pg_database \
                             WHERE datname ~ 'PATTERN' \\gexec\n";
/// Prints the script that ends the sessions and drops the databases.
const MYSQL_DROP: &str = "SELECT CONCAT('KILL ', ID, ';') FROM information_schema.PROCESSLIST \
                          WHERE DB REGEXP 'PATTERN' UNION ALL SELECT CONCAT('DROP DATABASE `', \
                          SCHEMA_NAME, '`;') FROM information_schema.SCHEMATA WHERE \
                          SCHEMA_NAME REGEXP 'PATTERN';";

#[cfg(test)]
mod tests;
