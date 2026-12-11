//! Seeded replay (decisions 94 to 97): the code runs against real temporary
//! stores, only those that the capture used (`stores`, decision 320), that
//! hold what it read. Every other call comes from the recording. The app
//! reaches the stores only through seeded streams of the replay channel
//! (decision 338). A capture with overlap runs `SEEDED_RUNS` times, and each
//! later run moves the calls whose live result differed (`Turns`, decision 178).

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use reproit_engine::bridge::{CONNECTIONS, Fault, Limit, Store, pipe};
use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::matcher::first_left;
use reproit_engine::seed::{
    self, Holds, Plan, Recorded, SCHEMA_QUERY, Schema, StandIns, server_failure,
};
use reproit_engine::serve::{
    Divergence, ENV_SEEDED_DATABASE, ENV_SEEDED_STAND_INS, ENV_SEEDED_STORES, Forward,
    ReplayServer, SeededCall, SeededCalls, UnixStream, Unrecorded,
};
use reproit_engine::turns::Turns;
use reproit_record::limits::{SEEDED_RUNS, SEEDED_TIME};
use reproit_record::{Body, Call, Capture, OperationId, Outcome, System, Verdict, config};
use tempfile::TempDir;

use crate::answer;
use crate::app::{self, Replay};
use crate::error::CliError;

mod hold;
mod mongodb;
mod mysql;
mod reach;
mod relay;
mod session;
mod shared;
mod stores;
use stores::{RedisServer, SqlServer, Stores, listed, product};

const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The detail of a run whose hold can have ended before its target was decided.
const LAPSED: &str = "the hold of a call that was pending at the crash can have ended before the \
                      run decided, so the call can have run and the run proves nothing. Run the \
                      check again";
const DEFAULT_MAJOR: u64 = 17;
/// A temporary database needs no durability, and replay runs faster without.
/// The log keeps no error, whose detail can hold a seeded value (decision 349).
const POSTGRES_FAST: &str =
    "-c fsync=off -c synchronous_commit=off -c full_page_writes=off -c log_min_messages=log";
const PG_SOCKET: &str = "/var/run/postgresql/.s.PGSQL.5432";
/// The database that `[seeded] migrate` fills once and each run copies.
const TEMPLATE: &str = "seed_template";
const STALLED: &str = "seeded replay could not keep the recorded order of the overlapping requests";
const OVERFLOW: &str = "the replay made more live calls than the seeded limit";
/// The `[seeded]` binaries of this machine take the place of the values in
/// the committed `reproit.toml` (decision 186).
pub const ENV_POSTGRES_BIN: &str = "REPROIT_SEEDED_POSTGRES_BIN";
pub const ENV_REDIS_SERVER: &str = "REPROIT_SEEDED_REDIS_SERVER";
pub const ENV_MYSQL_BIN: &str = "REPROIT_SEEDED_MYSQL_BIN";

pub fn check(
    replay: &Replay,
    capture: &Capture,
) -> Result<(Option<ReplayEnd>, Comparison), CliError> {
    let recorded = Recorded::of(capture);
    let machine = [ENV_POSTGRES_BIN, ENV_MYSQL_BIN, ENV_REDIS_SERVER].map(std::env::var_os);
    // A machine that names its binaries means them, also where Docker runs
    // but cannot serve the CLI (a CLI in a container with the host socket).
    let mongodb_bin = std::env::var_os(mongodb::ENV_MONGODB_BIN);
    let containers = machine.iter().all(Option::is_none) && mongodb_bin.is_none();
    let seeded = with_machine_paths(&replay.project.config.seeded, machine)?;
    let mut stores = Stores::of(capture, recorded.system);
    // A fix can make the first call of a store that the capture did not use.
    // Seeded replay then starts again with that store too. Each restart adds
    // a store, so there are at most as many restarts as stores.
    loop {
        // One look at the daemon for all stores of the check (decision 355).
        let any = stores.sql.is_some() || stores.redis || stores.mongodb;
        let daemon = any.then(|| reach::container_tool(containers));
        let daemon = daemon.unwrap_or_else(|| Err(String::new()));
        let mut servers = Servers::start_on(&seeded, stores, &recorded, &daemon)?;
        if stores.mongodb {
            let mongo = mongodb::Mongo::start_on(capture, &seeded, mongodb_bin.clone(), &daemon)?;
            servers.mongodb = Some(mongo);
        }
        migrate(replay, &mut servers)?;
        let (end, comparison) = runs(replay, capture, &servers, &recorded)?;
        match stores.with_store_of(end.deciding().map(|unrecorded| &unrecorded.call)) {
            Some(more) => stores = more,
            None => return Ok((Some(end), comparison)),
        }
    }
}

/// Runs `[seeded] migrate` once, when a SQL database or MongoDB runs, into the template that
/// each run copies. With no migrate, a run starts empty and needs no template.
fn migrate(replay: &Replay, servers: &mut Servers) -> Result<(), CliError> {
    let command = replay.project.config.seeded.migrate.as_ref();
    let Some(command) = command.filter(|_| servers.sql.is_some() || servers.mongodb.is_some())
    else {
        return Ok(());
    };
    let template = servers.named(TEMPLATE);
    if servers.sql.is_some() {
        servers.sql(None, &format!("CREATE DATABASE {template};"))?;
        servers.template = Some(template.clone());
    }
    let mut migrate = app::shell(replay.project, command);
    // A relay gets a loopback port for the time of migrate (decision 340).
    let (fault, mut kept) = (Fault::default(), Vec::new());
    if let Some(sql) = &servers.sql {
        let at = relay::local(&sql.address, product(sql.system), &fault, &mut kept)?;
        migrate.env("DATABASE_URL", sql.url(&at, &template));
    }
    if let Some(mongo) = &servers.mongodb {
        let at = relay::local(mongo.address(), "MongoDB", &fault, &mut kept)?;
        migrate.env("MONGODB_URL", mongodb::url(&at));
    }
    let ran = output(&mut migrate, "", "[seeded] migrate");
    drop(kept);
    ran.map_err(|error| match fault.first() {
        Some(cause) => CliError::Replay(format!("{error}. The forward failed: {cause}")),
        None => error,
    })?;
    if let Some(mongo) = &mut servers.mongodb {
        mongo.keep_schema()?;
    }
    Ok(())
}

/// The seeded runs on `servers`, until one does not pass or the time ends.
fn runs(
    replay: &Replay,
    capture: &Capture,
    servers: &Servers,
    recorded: &Recorded,
) -> Result<(ReplayEnd, Comparison), CliError> {
    let runs = if overlaps(capture) { SEEDED_RUNS } else { 1 };
    let operations: Vec<_> = app::driven(capture).chain([&capture.target]).collect();
    let mut turns = Turns::of(&operations);
    let (started, mut passed, mut last) = (Instant::now(), 0, None);
    while passed < runs && started.elapsed() < SEEDED_TIME {
        let seeded = (servers, recorded, &mut turns);
        let (end, mut comparison) = one_run(replay, capture, seeded, passed)?;
        passed += 1;
        if !matches!(comparison.verdict, Verdict::Fixed | Verdict::Same) {
            comparison.detail = format!("{} (seeded run {passed} of {runs})", comparison.detail);
            return Ok((end, comparison));
        }
        last = Some((end, comparison));
    }
    let (end, last) =
        last.ok_or_else(|| CliError::Replay("seeded replay ran out of time".into()))?;
    let (detail, limit) = (&last.detail, SEEDED_TIME.as_secs());
    let detail = match passed {
        1 => format!("{detail} (seeded)"),
        _ if passed == runs => format!("{detail} (seeded, all {runs} runs)"),
        _ => format!("{detail} (seeded, {passed} of {runs} runs in the {limit} s limit)"),
    };
    Ok((end, Comparison { detail, ..last }))
}

/// `file` with the machine paths (Postgres, MySQL, Redis). An empty or wrong
/// value is an error, never a silent fallback to the file.
fn with_machine_paths(
    file: &config::Seeded,
    [postgres, mysql, redis]: [Option<OsString>; 3],
) -> Result<config::Seeded, CliError> {
    let checked = |name: &str, value: Option<OsString>, (fits, kind): (fn(&Path) -> bool, &str)| {
        let Some(path) = value.map(PathBuf::from) else {
            return Ok(None);
        };
        if path.is_absolute() && fits(&path) {
            return Ok(Some(path));
        }
        let shown = path.display();
        let reason = format!("{name} must be the absolute path of {kind}, not \"{shown}\"");
        Err(CliError::Usage(reason))
    };
    let postgres = checked(ENV_POSTGRES_BIN, postgres, (Path::is_dir, "a directory"))?;
    let mysql = checked(ENV_MYSQL_BIN, mysql, (Path::is_dir, "a directory"))?;
    let redis = checked(ENV_REDIS_SERVER, redis, (Path::is_file, "a file"))?;
    Ok(config::Seeded {
        postgres: postgres.or_else(|| file.postgres.clone()),
        mysql: mysql.or_else(|| file.mysql.clone()),
        redis: redis.or_else(|| file.redis.clone()),
        ..file.clone()
    })
}

/// True when two operations that replay runs overlapped in the recording.
fn overlaps(capture: &Capture) -> bool {
    let all = app::driven(capture).chain([&capture.target]);
    let spans: Vec<_> = all.filter_map(|op| op.span).collect();
    let mut pairs = spans.iter().enumerate();
    pairs.any(|(i, a)| spans[i + 1..].iter().any(|b| a.overlaps(*b)))
}

fn one_run(
    replay: &Replay,
    capture: &Capture,
    (servers, recorded, turns): (&Servers, &Recorded, &mut Turns),
    index: usize,
) -> Result<(ReplayEnd, Comparison), CliError> {
    let database = servers.named(&format!("run{index}"));
    // The database of the run before goes, so a slot holds at most two (decision 349).
    let before = (index > 0).then(|| servers.named(&format!("run{}", index - 1)));
    let gone = before.map_or(String::new(), |b| format!("DROP DATABASE IF EXISTS {b};\n"));
    let copy = servers.template.as_ref().map(|t| format!(" TEMPLATE {t}"));
    let create = format!("CREATE DATABASE {database}{};", copy.unwrap_or_default());
    match servers.sql.as_ref().map(|sql| sql.system) {
        Some(System::Mysql) => mysql::create(servers, &database, &gone)?,
        Some(_) => drop(servers.sql(None, &(gone + &create))?),
        None => {}
    }
    // The first run finds Redis empty: just started, or emptied by its ready
    // check, and `[seeded] migrate` has no Redis (decision 355).
    if servers.redis.is_some() && index > 0 {
        servers.redis("FLUSHALL\n")?;
    }
    if let Some(mongo) = servers.mongodb.as_ref().filter(|_| index > 0) {
        mongo.reset()?;
    }
    let mut run = Run {
        servers,
        recorded,
        database,
        seeded: None,
        calls: SeededCalls::default(),
        order: turns.order(),
        fault: None,
        held: hold::Held::default(),
        unheld: None,
        lapsed: false,
        stand_ins: None,
    };
    let (end, comparison, _) = replay.run(capture, Some(&mut run))?;
    let calls = run.calls;
    // The app sees a failed server as an error of its own, so the verdict
    // would be about the code. Check the servers before any verdict.
    if let Some(cause) = outage(run.fault, servers.alive(), &calls.calls) {
        return Err(CliError::Replay(cause));
    }
    if let Some(reason) = run.unheld {
        return Ok((end, Comparison::new(Verdict::Unsupported, reason)));
    }
    if run.lapsed {
        return Ok((end, Comparison::new(Verdict::Incomplete, LAPSED.to_owned())));
    }
    turns.learn(&calls.calls);
    let incomplete = match run.seeded {
        Some(Err(reason)) => return Err(CliError::Replay(format!("seeded replay: {reason}"))),
        _ if calls.overflow => Some(Divergence::text(OVERFLOW)),
        Some(Ok((schema, plan))) => {
            match (plan.incomplete(&schema, &calls.calls), &servers.mongodb) {
                (None, Some(mongo)) => {
                    let unique = std::mem::take(&mut servers.probed.borrow_mut().unique);
                    mongo.incomplete(&calls.calls, (plan.rows(), &unique))?
                }
                (found, _) => found,
            }
        }
        None => None,
    };
    let v = &comparison.verdict;
    let decided = matches!(v, Verdict::Diverged | Verdict::Unsupported);
    // A pass after a stalled turn proves nothing (decision 126).
    let passed = matches!(v, Verdict::Fixed | Verdict::Same);
    let stalled = calls.stalled.filter(|_| passed);
    let stall = |id| Comparison::new(Verdict::Diverged, format!("{STALLED} ({id})"));
    let (end, comparison) = match (incomplete.filter(|_| !decided), stalled) {
        // The end names the read where seeded replay stopped, so the output
        // can print the `--answer` command for it.
        (Some(found), _) => {
            let comparison = Comparison::new(Verdict::Incomplete, found.reason.clone());
            match found.unrecorded {
                Some(_) => (ReplayEnd::Diverged(found), comparison),
                None => (end, comparison),
            }
        }
        (None, Some(id)) => (end, stall(id)),
        (None, None) => (end, comparison),
    };
    Ok(name_first_left(capture, &calls.calls, end, comparison))
}

/// Why a seeded run proves nothing about the code, when its servers or the
/// connections to them failed (decision 183).
fn outage(
    fault: Option<String>,
    alive: Result<(), CliError>,
    calls: &[SeededCall],
) -> Option<String> {
    let alive = alive.err().map(|error| error.to_string());
    let cause = fault.or(alive).or_else(|| server_failure(calls));
    let cause = cause.or_else(|| seed::mongodb::server_failure(calls))?;
    Some(format!(
        "a seeded store failed during the run, so the run proves nothing about the code: \
         {cause}. Check that the CLI can reach the containers, or set the local binaries \
         of the stores that the capture used ({ENV_POSTGRES_BIN} or {ENV_MYSQL_BIN}, \
         {ENV_REDIS_SERVER}, {})",
        mongodb::ENV_MONGODB_BIN
    ))
}

/// An unproven seeded run also names the first call where it left the
/// recording, when it stopped somewhere else. A stop at a call that the
/// capture holds is not the cause, so the first call that left becomes the
/// stop (trial 11). An ended prefix operation left by design, and the detail
/// names it, so its calls do not count (decision 264).
fn name_first_left(
    capture: &Capture,
    calls: &[SeededCall],
    end: ReplayEnd,
    mut comparison: Comparison,
) -> (ReplayEnd, Comparison) {
    let unproven = matches!(comparison.verdict, Verdict::Incomplete | Verdict::Diverged);
    let top = |id: &OperationId| app::top_operation(capture, id).clone();
    let ended_in = |d: &Divergence| Some(top(&d.unrecorded.as_ref()?.operation));
    let mut ended: Vec<OperationId> = Vec::new();
    if let ReplayEnd::AfterPrefixDivergence { prefix, .. } = &end {
        ended.extend(prefix.iter().filter_map(ended_in));
    }
    let kept = |c: &&SeededCall| !ended.contains(&top(&c.operation_id));
    let calls: Vec<SeededCall> = calls.iter().filter(kept).cloned().collect();
    let Some(left) = first_left(capture, &calls).filter(|_| unproven) else {
        return (end, comparison);
    };
    let stop = end.deciding();
    let at = |u: Option<&Unrecorded>| u.map(|u| (u.operation.clone(), u.call.key()));
    if at(stop) == at(left.unrecorded.as_ref()) {
        return (end, comparison);
    }
    let held =
        |u: &Unrecorded| answer::recorded_in(capture, Some(&u.operation), &u.call.key()).is_some();
    let (detail, reason) = (&comparison.detail, &left.reason);
    comparison.detail = format!("{detail}\nreplay first left the recording at {reason}");
    if stop.is_none_or(held) {
        return (ReplayEnd::Diverged(left), comparison);
    }
    (end, comparison)
}

/// One seeded run (decisions 94 and 95): what a replay needs besides the recording.
pub struct Run<'a> {
    servers: &'a Servers,
    recorded: &'a Recorded,
    database: String,
    seeded: Option<Result<(Schema, Plan), String>>,
    calls: SeededCalls,
    /// The order of the live state calls in this run.
    pub order: Vec<(OperationId, usize)>,
    /// The first failure on the way to a server.
    fault: Option<String>,
    /// The holds of the pending calls (`hold`).
    held: hold::Held,
    /// Why a pending call cannot be held, so the run proves nothing.
    unheld: Option<String>,
    /// A hold can have ended before the target was decided (decision 360).
    lapsed: bool,
    /// The file of the stand-ins that the SDK binds (decision 325).
    stand_ins: Option<PathBuf>,
}

impl Run<'_> {
    /// Forwards the seeded streams of `server` to the stores that run, and
    /// gives the app's seeded environment. The app gets no store addresses.
    pub fn prepare(&mut self, server: &ReplayServer, dir: &Path) -> Vec<(&'static str, String)> {
        let mut to = Vec::new();
        let mut env = Vec::new();
        if let Some(sql) = &self.servers.sql {
            let mysql = sql.system == System::Mysql;
            let store = if mysql { Store::Mysql } else { Store::Postgres };
            to.push((store, product(sql.system), sql.address.clone()));
            env.push((ENV_SEEDED_DATABASE, self.database.clone()));
            let stand_ins = self.stand_ins.insert(dir.join("stand-ins.json"));
            env.push((ENV_SEEDED_STAND_INS, stand_ins.display().to_string()));
        }
        if let Some(redis) = &self.servers.redis {
            to.push((Store::Redis, "Redis", redis.address.clone()));
        }
        if let Some(mongo) = &self.servers.mongodb {
            to.push((Store::Mongodb, "MongoDB", mongo.address().clone()));
        }
        let names: Vec<_> = to.iter().map(|(store, ..)| store.name()).collect();
        env.push((ENV_SEEDED_STORES, names.join(",")));
        server.forward_seeded(forward(to));
        env
    }

    /// Writes the recorded state after the app's startup made the schema (none without SQL).
    pub fn seed(&mut self) -> Result<(), String> {
        let psql = |sql: &str| self.servers.sql(Some(&self.database), sql);
        let query = self.servers.sql.as_ref().map(|sql| match sql.system {
            System::Mysql => seed::MYSQL_SCHEMA_QUERY,
            _ => SCHEMA_QUERY,
        });
        let parse = |text: String| Schema::parse(&text).map_err(CliError::Replay);
        let schema = query.map_or(Ok(Schema::default()), |query| psql(query).and_then(parse));
        let seeded = schema.and_then(|schema| {
            let plan = self.recorded.plan(&schema);
            if let Some(table) = &plan.missing {
                return Err(CliError::Replay(format!(
                    "the seeded database has no table {table} after the app's startup. An app \
                     that does not create its schema at startup needs [seeded] migrate in \
                     reproit.toml, for example migrate = \"npx prisma migrate deploy\""
                )));
            }
            if query.is_some() {
                psql(&plan.sql)?;
            }
            if let Some(path) = &self.stand_ins {
                write_stand_ins(path, &plan.stand_ins)?;
            }
            if !plan.redis.is_empty() {
                self.servers.redis(&plan.redis)?;
            }
            if let Some(mongo) = &self.servers.mongodb {
                mongo.seed()?;
            }
            Ok((schema, plan))
        });
        let seeded = self.seeded.insert(seeded.map_err(|e| e.to_string()));
        seeded.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// Before the target starts, holds its calls that were pending at the
    /// crash, so they wait as in production and a timeout of a fix ends them
    /// (decisions 240 and 253).
    pub fn hold(&mut self, capture: &Capture) {
        let Some(Ok((schema, _))) = &self.seeded else {
            return;
        };
        let effects = &capture.target.effects;
        let pending = effects.iter().filter(|e| e.waited_ms().is_some());
        let pending: Vec<&Call> = pending.map(|e| &e.call).collect();
        let Some(wait_ms) = capture.pending_wait_ms().filter(|_| !pending.is_empty()) else {
            return;
        };
        let margin = app::PENDING_GRACE + hold::MARGIN;
        let hold_ms = wait_ms.saturating_add(margin.as_millis().try_into().unwrap_or(u64::MAX));
        let grant_ms = READY_TIMEOUT.as_millis().try_into().unwrap_or(u64::MAX);
        let lasts = hold::Lasts {
            hold: Duration::from_millis(hold_ms),
            grant: READY_TIMEOUT,
        };
        match Holds::of(schema, self.recorded.system, &pending, (hold_ms, grant_ms)) {
            Err(reason) => self.unheld = Some(reason),
            Ok(holds) => match hold::Held::start(self.servers, &self.database, &holds, lasts) {
                Ok(held) => self.held = held,
                Err(error) => self.fault = Some(error.to_string()),
            },
        }
    }

    /// `end` with the recorded mask where the app gave the stand-in of that
    /// mask, so the outcome compares with the recording (decision 325).
    pub fn adopt_masks(&self, expected: &Outcome, end: &mut ReplayEnd) {
        let Some(Ok((_, plan))) = &self.seeded else {
            return;
        };
        match (end, &expected.body) {
            (ReplayEnd::AfterPrefixDivergence { end, .. }, _) => self.adopt_masks(expected, end),
            (ReplayEnd::Outcome { outcome, .. }, Body::Json { value: recorded }) => {
                if let Body::Json { value } = &mut outcome.body {
                    plan.stand_ins.adopt(recorded, value);
                }
            }
            _ => {}
        }
    }

    /// The target was decided at `at`. A hold that can have ended by itself
    /// before then can have let a held call run, so the run proves nothing.
    pub fn decided(&mut self, at: Instant) {
        self.lapsed = self.held.ended_by(at);
    }

    pub fn finish(&mut self, calls: SeededCalls) {
        self.calls = calls;
        if let Err(error) = self.held.release(self.servers) {
            self.fault.get_or_insert(error.to_string());
        }
        self.fault = self.fault.take().or(self.calls.fault.take());
    }
}

/// Where the CLI reaches a server: a socket on this machine, or a relay in
/// its container (decision 340).
#[derive(Clone, Debug)]
pub enum Address {
    Unix(PathBuf),
    Tcp(String),
    Exec(relay::Exec),
}

/// Where a client on this machine, such as `[seeded] migrate`, connects.
#[derive(Clone, Debug)]
pub enum Local {
    Unix(PathBuf),
    Tcp(String),
}

/// The temporary stores that the capture used. Dropping them stops them.
struct Servers {
    sql: Option<SqlServer>,
    redis: Option<RedisServer>,
    mongodb: Option<mongodb::Mongo>,
    /// `rm -f` of the containers, `pg_ctl stop`, or `mysqladmin shutdown`.
    stop_commands: Vec<Command>,
    processes: Vec<Child>,
    /// The temporary folder of the sockets and the local data.
    dir: TempDir,
    /// Lease shared containers (decision 349), not start the run's own.
    share: bool,
    /// The SQL database that `[seeded] migrate` filled, which each run copies.
    template: Option<String>,
    /// The one `docker exec` of the SQL scripts of this check (decision 356).
    session: Mutex<Option<session::Session>>,
    /// What the ready check of a leased server read for `clean`.
    probed: std::cell::RefCell<shared::Probed>,
}

impl Servers {
    /// The SQL server and Redis of `stores`: containers on `daemon` when
    /// containers are allowed and Docker or Podman runs, else the `[seeded]` binaries. A
    /// capture that used neither starts nothing here.
    fn start_on(
        seeded: &config::Seeded,
        stores: Stores,
        of: &Recorded,
        daemon: &Result<reach::Daemon, String>,
    ) -> Result<Servers, CliError> {
        let mut servers = Servers::new()?;
        servers.share = true;
        if stores.sql.is_none() && !stores.redis {
            return Ok(servers);
        }
        servers.run(seeded, stores, of, daemon.as_ref().map_err(String::as_str))?;
        Ok(servers)
    }

    fn new() -> Result<Servers, CliError> {
        Ok(Servers {
            sql: None,
            redis: None,
            mongodb: None,
            stop_commands: Vec::new(),
            processes: Vec::new(),
            dir: reach::temp_dir()?,
            share: false,
            template: None,
            probed: std::cell::RefCell::default(),
            session: Mutex::default(),
        })
    }

    /// Starts the SQL server and Redis of `stores` on `daemon`, else from
    /// the binaries, and connects once to each when it is ready.
    fn run(
        &mut self,
        seeded: &config::Seeded,
        stores: Stores,
        of: &Recorded,
        daemon: Result<&reach::Daemon, &str>,
    ) -> Result<(), CliError> {
        match daemon {
            Ok(daemon) => stores::run_containers(self, daemon, stores, of.major)?,
            Err(silent) => stores::local(self, seeded, stores, silent)?,
        }
        self.wait_ready()?;
        if let Some(lease) = self.sql.as_ref().and_then(|sql| sql.lease.as_ref()) {
            // No mark only costs the next check a read of the log.
            let _ = std::fs::File::create(lease.sockets().join(shared::READY));
        }
        let endpoint = daemon.map_or("local binaries", |daemon| &daemon.endpoint);
        if let Some(sql) = &self.sql {
            reach::reach(product(sql.system), &sql.address, endpoint)?;
        }
        if let Some(redis) = &self.redis {
            reach::reach("Redis", &redis.address, endpoint)?;
        }
        self.clean()
    }

    /// The SQL server. A call that needs it when the capture used no SQL store is a fault.
    fn sql_server(&self) -> Result<&SqlServer, CliError> {
        let reason = "seeded replay started no SQL server, because the capture used no SQL store";
        let sql = self.sql.as_ref();
        sql.ok_or_else(|| CliError::Replay(reason.into()))
    }

    /// The SQL client in `database`, or in the server's own database, and
    /// whether the server is MySQL.
    fn client(&self, database: Option<&str>) -> Result<(Command, bool), CliError> {
        let sql = self.sql_server()?;
        let mut command = Command::new(&sql.command[0]);
        command.args(&sql.command[1..]);
        let mysql = sql.system == System::Mysql;
        if mysql {
            command.args(database);
        } else {
            let database = database.unwrap_or("postgres");
            command.args(["-U", "reproit", "-d", database, "-X", "-q"]);
        }
        Ok((command, mysql))
    }

    /// Runs a script in `database`, or in the server's own database.
    fn sql(&self, database: Option<&str>, script: &str) -> Result<String, CliError> {
        self.sql_with(database, &[], script)
    }

    /// As `sql`, with `more` client options. A server in a container runs all
    /// scripts of a check through one `docker exec` (decision 356).
    fn sql_with(&self, at: Option<&str>, more: &[&str], script: &str) -> Result<String, CliError> {
        let sql = self.sql_server()?;
        let mysql = sql.system == System::Mysql;
        let mut options: Vec<&str> = Vec::new();
        if mysql {
            options.extend(at);
        } else {
            options.extend(["-U", "reproit", "-d", at.unwrap_or("postgres"), "-X", "-q"]);
            options.extend(["-A", "-t", "-v", "ON_ERROR_STOP=1", "-f", "-"]);
        }
        options.extend(more);
        let what = if mysql { "mysql" } else { "psql" };
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if session.as_ref().is_none_or(|s| s.broken) {
            *session = session::Session::start(&sql.command).transpose()?;
        }
        if let Some(open) = session.as_mut() {
            let ran = open.run(&options, script, what);
            if !(ran.is_err() && open.broken) {
                return ran;
            }
            let why;
            (*session, why) = session::Session::reopen(&sql.command, what);
            let with = |e: CliError| CliError::Replay(format!("{e}. {}", why.unwrap_or_default()));
            return ran.map_err(with);
        }
        let mut command = Command::new(&sql.command[0]);
        output(command.args(&sql.command[1..]).args(&options), script, what)
    }

    fn redis(&self, script: &str) -> Result<(), CliError> {
        let Some(redis) = &self.redis else {
            let reason = "seeded replay started no Redis, because the capture used no Redis";
            return Err(CliError::Replay(reason.into()));
        };
        let mut command = Command::new(&redis.command[0]);
        let output = output(command.args(&redis.command[1..]), script, "redis-cli")?;
        let failed = |line: &&str| line.starts_with("ERR") || line.contains("(error)");
        let error = |line| CliError::Replay(format!("redis-cli: {line}"));
        output.lines().find(failed).map(error).map_or(Ok(()), Err)
    }

    fn alive(&self) -> Result<(), CliError> {
        let failed = |server: &str, e: CliError| CliError::Replay(format!("{server}: {e}"));
        if let Some(sql) = &self.sql {
            self.sql(None, "SELECT 1;")
                .map_err(|e| failed(product(sql.system), e))?;
        }
        if self.redis.is_some() {
            self.redis("PING\n").map_err(|e| failed("Redis", e))?;
        }
        let mongo = self
            .mongodb
            .as_ref()
            .map_or(Ok(String::new()), mongodb::Mongo::alive);
        self.probed.borrow_mut().unique = mongo.map_err(|e| failed("MongoDB", e))?;
        Ok(())
    }

    /// The names of the SQL server and Redis, of those that run, that are not ready yet.
    fn not_ready(&self) -> Vec<&'static str> {
        let mut waiting = Vec::new();
        if let Some(sql) = &self.sql
            && !(sql.initialized() && self.probe_sql().is_ok())
        {
            waiting.push(product(sql.system));
        }
        if self.redis.is_some() && self.probe_redis().is_err() {
            waiting.push("Redis");
        }
        waiting
    }

    /// Waits for the SQL server and Redis. The error names only the stores that did not start.
    fn wait_ready(&self) -> Result<(), CliError> {
        let started = Instant::now();
        loop {
            let waiting = self.not_ready();
            if waiting.is_empty() {
                return Ok(());
            }
            // The client line of a container is `docker exec -i <name> ...`.
            let redis = self.redis.iter().map(|r| &r.command);
            let lines = self.sql.iter().map(|s| &s.command).chain(redis);
            let mut exec = lines.filter(|c| c.len() > 3 && c[1] == "exec");
            if let Some([why, _]) = exec.find_map(|c| reach::stopped(&c[0], &c[3])) {
                let reason = format!("the seeded {} did not start: {why}", listed(&waiting));
                return Err(CliError::Replay(reason));
            }
            if started.elapsed() > READY_TIMEOUT {
                let (names, limit) = (listed(&waiting), READY_TIMEOUT);
                let reason = format!("the seeded {names} did not start within {limit:?}");
                return Err(CliError::Replay(reason));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stops the servers and gives how each local process ended.
    fn stop(&mut self) -> Vec<std::process::ExitStatus> {
        self.release();
        for command in &mut self.stop_commands {
            let _ = output(command, "", "stop");
        }
        let end = |mut child: Child| (child.kill(), child.wait()).1.ok();
        self.processes.drain(..).filter_map(end).collect()
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop();
    }
}

fn argv<S: AsRef<OsStr>>(parts: &[S]) -> Vec<OsString> {
    parts.iter().map(|part| part.as_ref().to_owned()).collect()
}

/// Writes the stand-ins for the SDK: whole or not at all, because the app
/// reads the file at its first masked parameter.
fn write_stand_ins(path: &Path, stand_ins: &StandIns) -> Result<(), CliError> {
    let io = |e: std::io::Error| CliError::io("stand-in file", &e);
    let text = serde_json::to_string(&stand_ins.parameters());
    let text = text.map_err(|e| CliError::Replay(format!("stand-in file: {e}")))?;
    let written = path.with_extension("part");
    std::fs::write(&written, text).map_err(io)?;
    std::fs::rename(&written, path).map_err(io)
}

/// Runs `command` with `input` on stdin and returns its stdout. A command
/// made by `shared::exec` keeps its input open until its output ends, and
/// output that lost its end is an error, never a short answer.
fn output(command: &mut Command, input: &str, what: &str) -> Result<String, CliError> {
    let head = shared::head(command, Some(input.len()));
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let child = command.stderr(Stdio::piped()).spawn();
    let mut child = child.map_err(|e| CliError::Replay(format!("cannot run {what}: {e}")))?;
    let io = |e: std::io::Error| CliError::io(what, &e);
    let mut stdin = child.stdin.take();
    if let Some(stdin) = stdin.as_mut() {
        let input = head.clone().unwrap_or_default() + input;
        stdin.write_all(input.as_bytes()).map_err(io)?;
    }
    stdin = stdin.filter(|_| head.is_some());
    let output = child.wait_with_output().map_err(io);
    drop(stdin);
    let output = output?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let Some(_) = head else { return Ok(text) };
        let text = text
            .strip_suffix(&format!("{}\n", shared::DONE))
            .map(str::to_owned);
        let cut = format!("{what}: the output of the container ended before the command did");
        return text.ok_or(CliError::Replay(cut));
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(CliError::Replay(format!("{what} failed: {}", error.trim())))
}

/// Forwards each seeded stream to the server of its store, at most
/// `CONNECTIONS` at once for each store. A store that does not run, a stream
/// too many, and a server that the CLI cannot reach close the stream with a
/// fault (decision 183).
fn forward(to: Vec<(Store, &'static str, Address)>) -> Forward {
    let limits = std::iter::repeat_with(Limit::default);
    let to: Vec<_> = to.into_iter().zip(limits).collect();
    Box::new(move |store, app, fault: &Fault| {
        let Some(((_, name, address), limit)) = to.iter().find(|((s, ..), _)| *s == store) else {
            let store = store.name();
            let text = format!("the app opened a stream to {store}, which does not run");
            return fault.record(text);
        };
        let Some(slot) = limit.take() else {
            let text = format!("the app opened more than {CONNECTIONS} connections to the seeded");
            return fault.record(format!("{text} {name} at once"));
        };
        let (address, fault, name) = (address.clone(), fault.clone(), *name);
        let thread = std::thread::Builder::new().name("reproit-seeded-forward".into());
        let _ = thread.spawn(move || {
            let broke = Some((fault.clone(), name.to_owned()));
            let piped = match &address {
                Address::Unix(at) => {
                    UnixStream::connect(at).and_then(|s| pipe(app, s, slot, broke))
                }
                Address::Tcp(at) => TcpStream::connect(at).and_then(|s| pipe(app, s, slot, broke)),
                Address::Exec(exec) => exec
                    .open(broke.clone())
                    .and_then(|s| pipe(app, s, slot, broke)),
            };
            if let Err(error) = piped {
                fault.record(format!("cannot reach the seeded {name}: {error}"));
            }
        });
    })
}

#[cfg(test)]
mod tests;
