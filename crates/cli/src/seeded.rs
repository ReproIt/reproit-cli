//! Seeded replay (decisions 94 to 97): the code runs against real temporary
//! stores, only those that the capture used (`stores`, decision 320), that
//! hold what it read. Every other call comes from the recording. The app
//! reaches the stores only through relays on Unix sockets in the replay
//! directory. A capture with overlap runs `SEEDED_RUNS` times, and each later
//! run moves the calls whose live result differed (`Turns`, decision 178).

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::matcher::first_left;
use reproit_engine::seed::{
    self, Holds, Plan, Recorded, SCHEMA_QUERY, Schema, StandIns, server_failure,
};
use reproit_engine::serve::{
    Divergence, ENV_SEEDED_DATABASE, ENV_SEEDED_MYSQL, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS,
    ENV_SEEDED_STAND_INS, SeededCall, SeededCalls, Unrecorded,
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
mod stores;
use stores::{RedisServer, SqlServer, Stores, listed, product};

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAJOR: u64 = 17;
/// A temporary database needs no durability, and replay runs faster without.
const POSTGRES_FAST: &str = "-c fsync=off -c synchronous_commit=off -c full_page_writes=off";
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
    if cfg!(windows) {
        let detail = "seeded replay does not run on Windows (decision 97)";
        return Ok((None, Comparison::new(Verdict::Unsupported, detail)));
    }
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
        let mut servers = Servers::start(&seeded, stores, &recorded, containers)?;
        if stores.mongodb {
            let mongo = mongodb::Mongo::start(capture, &seeded, mongodb_bin.clone(), containers)?;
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

/// Makes the template database and runs `[seeded] migrate` once. Migrate
/// fills a SQL database or MongoDB, so it runs only when one of them runs.
fn migrate(replay: &Replay, servers: &mut Servers) -> Result<(), CliError> {
    if servers.sql.is_some() {
        servers.sql(None, &format!("CREATE DATABASE {TEMPLATE};"))?;
    }
    let command = replay.project.config.seeded.migrate.as_ref();
    let Some(command) = command.filter(|_| servers.sql.is_some() || servers.mongodb.is_some())
    else {
        return Ok(());
    };
    let mut migrate = app::shell(replay.project, command);
    let sql = servers.sql.as_ref();
    migrate.envs(sql.map(|sql| ("DATABASE_URL", sql.url(TEMPLATE))));
    let mongo = servers.mongodb.as_ref();
    migrate.envs(mongo.map(|mongo| ("MONGODB_URL", mongo.url())));
    output(&mut migrate, "", "[seeded] migrate")?;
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
    let database = format!("run{index}");
    let create = format!("CREATE DATABASE {database} TEMPLATE {TEMPLATE};");
    match servers.sql.as_ref().map(|sql| sql.system) {
        Some(System::Mysql) => mysql::create(servers, &database, TEMPLATE)?,
        Some(_) => drop(servers.sql(None, &create)?),
        None => {}
    }
    if servers.redis.is_some() {
        servers.redis("FLUSHALL\n")?;
    }
    if let Some(mongo) = &servers.mongodb {
        mongo.reset()?;
    }
    let mut run = Run {
        servers,
        recorded,
        database,
        #[cfg(unix)]
        relays: Vec::new(),
        seeded: None,
        calls: SeededCalls::default(),
        order: turns.order(),
        fault: None,
        held: hold::Held::default(),
        unheld: None,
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
    turns.learn(&calls.calls);
    let incomplete = match run.seeded {
        Some(Err(reason)) => return Err(CliError::Replay(format!("seeded replay: {reason}"))),
        _ if calls.overflow => Some(Divergence::text(OVERFLOW)),
        Some(Ok((schema, plan))) => {
            match (plan.incomplete(&schema, &calls.calls), &servers.mongodb) {
                (None, Some(mongo)) => mongo.incomplete(&calls.calls, plan.rows())?,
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
    relay_fault: Option<String>,
    alive: Result<(), CliError>,
    calls: &[SeededCall],
) -> Option<String> {
    let alive = alive.err().map(|error| error.to_string());
    let cause = relay_fault.or(alive).or_else(|| server_failure(calls));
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
    #[cfg(unix)]
    relays: Vec<relay::Relay>,
    seeded: Option<Result<(Schema, Plan), String>>,
    calls: SeededCalls,
    /// The order of the live state calls in this run.
    pub order: Vec<(OperationId, usize)>,
    /// The first failure of a relay to reach a server.
    fault: Option<String>,
    /// The holds of the pending calls (`hold`).
    held: hold::Held,
    /// Why a pending call cannot be held, so the run proves nothing.
    unheld: Option<String>,
    /// The file of the stand-ins that the SDK binds (decision 325).
    stand_ins: Option<PathBuf>,
}

impl Run<'_> {
    /// Starts the relays and gives the app's seeded environment, for the stores that run.
    #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
    pub fn prepare(&mut self, dir: &Path) -> Result<Vec<(&'static str, String)>, String> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let mut env = Vec::new();
        if let Some(sql) = &self.servers.sql {
            // A Postgres client takes the directory of the socket.
            let (variable, given, socket) = match sql.system {
                System::Mysql => (ENV_SEEDED_MYSQL, "mysql.sock", "mysql.sock"),
                _ => (ENV_SEEDED_POSTGRES, "pg", "pg/.s.PGSQL.5432"),
            };
            let (given, socket) = (dir.join(given), dir.join(socket));
            std::fs::create_dir_all(socket.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
            let server = sql.system.to_string();
            #[cfg(unix)]
            self.relays
                .push(relay::Relay::start(&server, &socket, &sql.address)?);
            env.push((variable, text(&given)));
            env.push((ENV_SEEDED_DATABASE, self.database.clone()));
            let stand_ins = self.stand_ins.insert(dir.join("stand-ins.json"));
            env.push((ENV_SEEDED_STAND_INS, text(stand_ins)));
        }
        if let Some(redis) = &self.servers.redis {
            let socket = dir.join("redis.sock");
            #[cfg(unix)]
            self.relays
                .push(relay::Relay::start("Redis", &socket, &redis.address)?);
            env.push((ENV_SEEDED_REDIS, text(&socket)));
        }
        #[cfg(unix)]
        if let Some(mongo) = &self.servers.mongodb {
            let (relay, value) = mongo.relay(&dir.join(mongodb::SOCKET))?;
            self.relays.push(relay);
            env.push(value);
        }
        Ok(env)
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
        match Holds::of(schema, self.recorded.system, &pending, hold_ms) {
            Err(reason) => self.unheld = Some(reason),
            Ok(holds) => match hold::Held::start(self.servers, &self.database, &holds) {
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

    pub fn finish(&mut self, calls: SeededCalls) {
        self.calls = calls;
        if let Err(error) = self.held.release(self.servers) {
            self.fault.get_or_insert(error.to_string());
        }
        #[cfg(unix)]
        {
            let relay = self.relays.iter().find_map(relay::Relay::fault);
            self.fault = self.fault.take().or(relay);
            self.relays.clear();
        }
    }
}

/// Where a server listens.
#[derive(Clone, Debug)]
pub enum Address {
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
}

impl Servers {
    /// The SQL server and Redis of `stores`: containers when `images` allows
    /// them and Docker or Podman runs, else the `[seeded]` binaries. A
    /// capture that used neither starts nothing here.
    fn start(
        seeded: &config::Seeded,
        stores: Stores,
        of: &Recorded,
        images: bool,
    ) -> Result<Servers, CliError> {
        let mut servers = Servers {
            sql: None,
            redis: None,
            mongodb: None,
            stop_commands: Vec::new(),
            processes: Vec::new(),
            dir: reach::temp_dir()?,
        };
        if stores.sql.is_none() && !stores.redis {
            return Ok(servers);
        }
        match reach::container_tool(images)? {
            Some(tool) => stores::run_containers(&mut servers, tool, stores, of.major)?,
            None => stores::local(&mut servers, seeded, stores)?,
        }
        servers.wait_ready()?;
        if let Some(sql) = &servers.sql {
            reach::reach(product(sql.system), &sql.address)?;
        }
        if let Some(redis) = &servers.redis {
            reach::reach("Redis", &redis.address)?;
        }
        Ok(servers)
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
        let (mut command, mysql) = self.client(database)?;
        if !mysql {
            command.args(["-A", "-t", "-v", "ON_ERROR_STOP=1", "-f", "-"]);
        }
        output(&mut command, script, if mysql { "mysql" } else { "psql" })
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
        let mongo = self.mongodb.as_ref().map_or(Ok(()), mongodb::Mongo::alive);
        mongo.map_err(|e| failed("MongoDB", e))
    }

    /// The names of the SQL server and Redis, of those that run, that are not ready yet.
    fn not_ready(&self) -> Vec<&'static str> {
        let mut waiting = Vec::new();
        if let Some(sql) = &self.sql
            && !(sql.initialized() && self.sql(None, "SELECT 1;").is_ok())
        {
            waiting.push(product(sql.system));
        }
        if self.redis.is_some() && self.redis("PING\n").is_err() {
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

/// Runs `command` with `input` on stdin and returns its stdout.
fn output(command: &mut Command, input: &str, what: &str) -> Result<String, CliError> {
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let child = command.stderr(Stdio::piped()).spawn();
    let mut child = child.map_err(|e| CliError::Replay(format!("cannot run {what}: {e}")))?;
    let io = |e: std::io::Error| CliError::io(what, &e);
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).map_err(io)?;
    }
    let output = child.wait_with_output().map_err(io)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(CliError::Replay(format!("{what} failed: {}", error.trim())))
}

/// Copies bytes between the app's Unix socket and a server, so the app needs no network.
#[cfg(unix)]
mod relay {
    use std::io::{self, ErrorKind, Read as _, Write as _};
    use std::net::{Shutdown, TcpStream};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::Address;

    /// Connections one relay serves at once. A pool rarely opens more than
    /// ten, and each one costs two threads.
    pub const RELAYED: usize = 64;

    /// The first failure on the way to a server, shared by the relay
    /// threads. The app sees it as an error of its own, so the run must
    /// report it apart (decision 183).
    type Fault = Arc<Mutex<Option<String>>>;

    fn record(fault: &Fault, text: String) {
        if let Ok(mut slot) = fault.lock() {
            slot.get_or_insert(text);
        }
    }

    pub struct Relay {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        fault: Fault,
    }

    impl Relay {
        /// `server` names the server in a fault.
        pub fn start(server: &str, at: &Path, to: &Address) -> Result<Relay, String> {
            let listener =
                UnixListener::bind(at).map_err(|e| format!("relay {}: {e}", at.display()))?;
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
            let (stop, to) = (Arc::new(AtomicBool::new(false)), to.clone());
            let (active, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::clone(&stop));
            let (fault, server) = (Fault::default(), server.to_owned());
            let found = fault.clone();
            let thread = std::thread::Builder::new().name("reproit-seeded-relay".into());
            let thread = thread.spawn(move || {
                let note = |text: String| record(&found, text);
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((client, _)) if active.load(Ordering::Relaxed) < 2 * RELAYED => {
                            let _ = client.set_nonblocking(false);
                            if let Err(error) = pipe(client, &to, &active, &found, &server) {
                                note(format!("cannot reach the seeded {server}: {error}"));
                            }
                        }
                        Ok(_) => note(format!(
                            "the app opened more than {RELAYED} connections to the seeded \
                             {server} at once"
                        )),
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => {
                            note(format!("the relay to the seeded {server}: {error}"));
                            return;
                        }
                    }
                }
            });
            let thread = Some(thread.map_err(|e| e.to_string())?);
            Ok(Relay {
                stop,
                thread,
                fault,
            })
        }

        pub fn fault(&self) -> Option<String> {
            self.fault.lock().ok()?.clone()
        }
    }

    impl Drop for Relay {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A server that refuses the connection closes the app's side too. A TCP
    /// server's socket is held as a `UnixStream`, because the relay only
    /// reads, writes, and shuts down, which work the same on any socket.
    fn pipe(
        client: UnixStream,
        to: &Address,
        active: &Arc<AtomicUsize>,
        fault: &Fault,
        server_name: &str,
    ) -> io::Result<()> {
        let server = match to {
            Address::Unix(path) => UnixStream::connect(path)?,
            Address::Tcp(address) => UnixStream::from(OwnedFd::from(TcpStream::connect(address)?)),
        };
        let (client_copy, server_copy) = (client.try_clone()?, server.try_clone()?);
        active.fetch_add(2, Ordering::Relaxed);
        copy(client, server_copy, Arc::clone(active), None);
        let from_server = (fault.clone(), server_name.to_owned());
        copy(server, client_copy, Arc::clone(active), Some(from_server));
        Ok(())
    }

    /// Copies until the end of `from`. A read error on the server side is a
    /// fault: the server broke the connection. Another error ends the
    /// connection, as when the app process ends.
    fn copy(
        mut from: UnixStream,
        mut to: UnixStream,
        active: Arc<AtomicUsize>,
        server: Option<(Fault, String)>,
    ) {
        let pipe = std::thread::Builder::new().name("reproit-seeded-pipe".into());
        let _ = pipe.spawn(move || {
            let mut buffer = vec![0_u8; 64 * 1024];
            loop {
                let read = match from.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => {
                        if let Some((fault, name)) = &server {
                            let text = format!("the seeded {name} broke a connection: {error}");
                            record(fault, text);
                        }
                        break;
                    }
                };
                if to.write_all(&buffer[..read]).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(Shutdown::Write);
            active.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
