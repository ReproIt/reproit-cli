//! Seeded replay (decisions 94 to 97): the code runs against a real temporary
//! SQL server (Postgres, or MySQL in `mysql`) and Redis that hold what the
//! capture read, and every other call comes from the recording. The app
//! reaches the servers only through relays on Unix sockets in the replay
//! directory. A capture with overlap runs `SEEDED_RUNS` times, and each later
//! run moves the calls whose live result differed (`Turns`, decision 178).

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::matcher::first_left;
use reproit_engine::seed::{self, Plan, Recorded, SCHEMA_QUERY, Schema, server_failure};
use reproit_engine::serve::{
    Divergence, ENV_SEEDED_DATABASE, ENV_SEEDED_MYSQL, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS,
    SeededCall, SeededCalls, Unrecorded,
};
use reproit_engine::turns::Turns;
use reproit_record::limits::{SEEDED_RUNS, SEEDED_TIME};
use reproit_record::{Capture, OperationId, System, Verdict, config};
use tempfile::TempDir;

use crate::answer;
use crate::app::{self, Replay};
use crate::error::CliError;

mod mongodb;
mod mysql;
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAJOR: u64 = 17;
/// A temporary database needs no durability, and replay runs faster without.
const POSTGRES_FAST: &str = "-c fsync=off -c synchronous_commit=off -c full_page_writes=off";
const PG_SOCKET: &str = "/var/run/postgresql/.s.PGSQL.5432";
const REDIS_ARGS: [&str; 4] = ["--save", "", "--appendonly", "no"];
/// The database that `[seeded] migrate` fills once and each run copies.
const TEMPLATE: &str = "seed_template";
const STALLED: &str = "seeded replay could not keep the recorded order of the overlapping requests";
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
    // A live server would answer a call that waited in production. Only a
    // Postgres statement can wait again, on a table lock (decision 240).
    let pending = capture
        .target
        .effects
        .iter()
        .filter(|e| e.pending_ms.is_some());
    let statements = pending.filter_map(|e| e.call.statement());
    if let Some((system, ..)) = statements
        .into_iter()
        .find(|(s, ..)| *s != System::Postgres)
    {
        let detail = format!("seeded replay cannot hold a {system} call pending at the crash");
        return Ok((None, Comparison::new(Verdict::Unsupported, detail)));
    }
    let recorded = Recorded::of(capture);
    let machine = [ENV_POSTGRES_BIN, ENV_MYSQL_BIN, ENV_REDIS_SERVER].map(std::env::var_os);
    // A machine that names its binaries means them, also where Docker runs
    // but cannot serve the CLI (a CLI in a container with the host socket).
    let mongodb_bin = std::env::var_os(mongodb::ENV_MONGODB_BIN);
    let containers = machine.iter().all(Option::is_none) && mongodb_bin.is_none();
    let seeded = with_machine_paths(&replay.project.config.seeded, machine)?;
    let mut servers = Servers::start(&seeded, &recorded, containers)?;
    servers.mongodb = mongodb::Mongo::start(capture, &seeded, mongodb_bin, containers)?;
    servers.sql(None, &format!("CREATE DATABASE {TEMPLATE};"))?;
    if let Some(command) = &replay.project.config.seeded.migrate {
        let mut migrate = app::shell(replay.project, command);
        migrate.env("DATABASE_URL", servers.url(TEMPLATE));
        if let Some(mongo) = &servers.mongodb {
            migrate.env("MONGODB_URL", mongo.url());
        }
        output(&mut migrate, "", "[seeded] migrate")?;
        if let Some(mongo) = &mut servers.mongodb {
            mongo.keep_schema()?;
        }
    }
    let runs = if overlaps(capture) { SEEDED_RUNS } else { 1 };
    let operations: Vec<_> = app::driven(capture).chain([&capture.target]).collect();
    let mut turns = Turns::of(&operations);
    let started = Instant::now();
    let (mut passed, mut last) = (0, None);
    while passed < runs && started.elapsed() < SEEDED_TIME {
        let seeded = (&servers, &recorded, &mut turns);
        let (end, mut comparison) = one_run(replay, capture, seeded, passed)?;
        passed += 1;
        if !matches!(comparison.verdict, Verdict::Fixed | Verdict::Same) {
            comparison.detail = format!("{} (seeded run {passed} of {runs})", comparison.detail);
            return Ok((Some(end), comparison));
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
    Ok((Some(end), Comparison { detail, ..last }))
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
        mongodb: file.mongodb.clone(),
        migrate: file.migrate.clone(),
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
    if servers.system == System::Mysql {
        mysql::create(servers, &database, TEMPLATE)?;
    } else {
        servers.sql(None, &create)?;
    }
    servers.redis("FLUSHALL\n")?;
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
        held: None,
    };
    let (end, comparison, _) = replay.run(capture, Some(&mut run))?;
    let calls = run.calls;
    // The app sees a failed server as an error of its own, so the verdict
    // would be about the code. Check the servers before any verdict.
    if let Some(cause) = outage(run.fault, servers.alive(), &calls.calls) {
        return Err(CliError::Replay(cause));
    }
    turns.learn(&calls.calls);
    let incomplete = match run.seeded {
        Some(Err(reason)) => return Err(CliError::Replay(format!("seeded replay: {reason}"))),
        _ if calls.overflow => Some(Divergence::text(
            "the replay made more live calls than the seeded limit",
        )),
        Some(Ok((schema, plan))) => plan.incomplete(&schema, &calls.calls).or_else(|| {
            let mongo = servers.mongodb.as_ref()?;
            mongo.incomplete(&calls.calls, plan.rows())
        }),
        None => None,
    };
    let v = &comparison.verdict;
    let decided = matches!(v, Verdict::Diverged | Verdict::Unsupported);
    // A pass after a stalled turn proves nothing (decision 126).
    let stalled = calls
        .stalled
        .filter(|_| matches!(v, Verdict::Fixed | Verdict::Same));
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
        (None, Some(id)) => (
            end,
            Comparison::new(Verdict::Diverged, format!("{STALLED} ({id})")),
        ),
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
    let cause = relay_fault
        .or_else(|| alive.err().map(|error| error.to_string()))
        .or_else(|| server_failure(calls))
        .or_else(|| mongodb::server_failure(calls))?;
    Some(format!(
        "the seeded database or cache failed during the run, so the run proves nothing \
         about the code: {cause}. Check that the CLI can reach the containers that it \
         starts (a CLI in a container that uses the host's Docker socket cannot reach their \
         sockets), or set {ENV_POSTGRES_BIN} or {ENV_MYSQL_BIN}, and {ENV_REDIS_SERVER}, to \
         local binaries"
    ))
}

/// An unproven seeded run also names the first call where it left the
/// recording, when it stopped somewhere else. A stop at a call that the
/// capture holds is not the cause, so the first call that left becomes the
/// stop (trial 11).
fn name_first_left(
    capture: &Capture,
    calls: &[SeededCall],
    end: ReplayEnd,
    mut comparison: Comparison,
) -> (ReplayEnd, Comparison) {
    let unproven = matches!(comparison.verdict, Verdict::Incomplete | Verdict::Diverged);
    let Some(left) = first_left(capture, calls).filter(|_| unproven) else {
        return (end, comparison);
    };
    let stop = end.unrecorded();
    let at = |u: Option<&Unrecorded>| u.map(|u| (u.operation.clone(), u.call.key()));
    if at(stop) == at(left.unrecorded.as_ref()) {
        return (end, comparison);
    }
    let held = |u: &Unrecorded| answer::recorded_in(capture, &u.call.key()).is_some();
    let (detail, reason) = (&comparison.detail, &left.reason);
    comparison.detail = format!("{detail}\nreplay first left the recording at {reason}");
    if stop.is_none_or(held) {
        return (ReplayEnd::Diverged(left), comparison);
    }
    (end, comparison)
}

/// One seeded run (decisions 94 and 95): what a replay needs besides the
/// recording.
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
    /// The session that locks the tables of a pending call (`hold`).
    held: Option<Child>,
}

impl Run<'_> {
    /// Starts the relays and gives the app's seeded environment.
    pub fn prepare(&mut self, dir: &Path) -> Result<Vec<(&'static str, String)>, String> {
        // A Postgres client takes the directory of the socket.
        let (variable, given, socket) = match self.servers.system {
            System::Mysql => (ENV_SEEDED_MYSQL, "mysql.sock", "mysql.sock"),
            _ => (ENV_SEEDED_POSTGRES, "pg", "pg/.s.PGSQL.5432"),
        };
        let (given, socket) = (dir.join(given), dir.join(socket));
        std::fs::create_dir_all(socket.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
        let redis = dir.join("redis.sock");
        #[cfg(unix)]
        {
            let name = &self.servers.system.to_string();
            let sql = relay::Relay::start(name, &socket, &self.servers.database);
            let redis_relay = relay::Relay::start("Redis", &redis, &self.servers.redis)?;
            self.relays.extend([sql?, redis_relay]);
        }
        let text = |path: &Path| path.to_string_lossy().into_owned();
        // Only the Unix MongoDB relay adds to the list.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut env = vec![
            (variable, text(&given)),
            (ENV_SEEDED_DATABASE, self.database.clone()),
            (ENV_SEEDED_REDIS, text(&redis)),
        ];
        #[cfg(unix)]
        if let Some(mongo) = &self.servers.mongodb {
            let (relay, value) = mongo.relay(&dir.join(mongodb::SOCKET))?;
            self.relays.push(relay);
            env.push(value);
        }
        Ok(env)
    }

    /// Writes the recorded state, after the app's startup made the schema.
    pub fn seed(&mut self) -> Result<(), String> {
        let psql = |sql: &str| self.servers.sql(Some(&self.database), sql);
        let query = match self.servers.system {
            System::Mysql => seed::MYSQL_SCHEMA_QUERY,
            _ => SCHEMA_QUERY,
        };
        let seeded = psql(query).and_then(|text| {
            let schema = Schema::parse(&text).map_err(CliError::Replay)?;
            let plan = self.recorded.plan(&schema);
            if let Some(table) = &plan.missing {
                return Err(CliError::Replay(format!(
                    "the seeded database has no table {table} after the app's startup. An app \
                     that does not create its schema at startup needs [seeded] migrate in \
                     reproit.toml, for example migrate = \"npx prisma migrate deploy\""
                )));
            }
            psql(&plan.sql)?;
            if !plan.redis.is_empty() {
                self.servers.redis(&plan.redis)?;
            }
            if let Some(mongo) = &self.servers.mongodb {
                mongo.seed()?;
            }
            Ok((schema, plan))
        });
        let seeded = seeded.map_err(|e| e.to_string());
        let result = seeded.as_ref().map(|_| ()).map_err(Clone::clone);
        self.seeded = Some(seeded);
        result
    }

    /// Before the target starts, locks the tables of its Postgres calls that
    /// were pending at the crash, so they wait as in production and a lock or
    /// statement timeout of a fix ends them (decision 240).
    pub fn hold(&mut self, capture: &Capture) {
        let Some(Ok((schema, _))) = &self.seeded else {
            return;
        };
        let pending = capture
            .target
            .effects
            .iter()
            .filter(|e| e.pending_ms.is_some());
        let mut scripts = pending.filter_map(|e| schema.pending_lock(e.call.statement()?.1));
        if let Some(script) = scripts.next() {
            match self.servers.hold(&self.database, &script) {
                Ok(child) => self.held = Some(child),
                Err(error) => self.fault = Some(error.to_string()),
            }
        }
    }

    /// Takes the live calls of the replay when it ends.
    pub fn finish(&mut self, calls: SeededCalls) {
        self.calls = calls;
        if let Some(mut held) = self.held.take() {
            let _ = held.kill();
            let _ = held.wait();
        }
        #[cfg(unix)]
        {
            self.fault = self.relays.iter().find_map(relay::Relay::fault);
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

/// The temporary SQL server and Redis. Dropping them stops them.
struct Servers {
    system: System,
    database: Address,
    redis: Address,
    /// The SQL client and `redis-cli` command lines that reach the servers.
    sql_command: Vec<OsString>,
    redis_command: Vec<OsString>,
    /// Containers: the `logs` command of the SQL container.
    logs_command: Option<Vec<OsString>>,
    /// `rm -f` of the containers, or `pg_ctl stop`: a killed Postgres keeps
    /// its shared memory, and macOS allows only 32 segments.
    stop_command: Command,
    /// The local server processes.
    processes: Vec<Child>,
    /// The MongoDB, when the capture holds a MongoDB call.
    mongodb: Option<mongodb::Mongo>,
    _dir: TempDir,
}

impl Servers {
    /// Containers when `images` allows them and Docker or Podman runs,
    /// else the `[seeded]` binaries.
    fn start(seeded: &config::Seeded, of: &Recorded, images: bool) -> Result<Servers, CliError> {
        let system = of.system;
        let dir = tempfile::Builder::new().prefix("reproit-seeded-").tempdir();
        let dir = dir.map_err(|e| CliError::io("temporary directory", &e))?;
        let info = ["info", "--format", "{{.ServerVersion}}"];
        let runs = |tool: &&str| images && output(Command::new(tool).args(info), "", tool).is_ok();
        let tool = ["docker", "podman"].into_iter().find(runs);
        let (bin, variable) = match system {
            System::Mysql => (&seeded.mysql, ENV_MYSQL_BIN),
            _ => (&seeded.postgres, ENV_POSTGRES_BIN),
        };
        let servers = match (tool, system, bin, &seeded.redis) {
            (Some(tool), ..) => run_containers(tool, of, dir)?,
            (None, System::Mysql, Some(bin), Some(redis)) => mysql::local(bin, redis, dir)?,
            (None, _, Some(bin), Some(redis)) => local(bin, redis, dir)?,
            _ => {
                let name = product(system);
                let reason = format!(
                    "seeded replay needs Docker or Podman, or local {name} and Redis \
                     binaries: set {variable} and {ENV_REDIS_SERVER} on this machine, \
                     or [seeded] {system} and redis in reproit.toml"
                );
                return Err(CliError::Replay(reason));
            }
        };
        servers.wait_ready()?;
        Ok(servers)
    }

    /// Runs a script in `database`, or in the server's own database.
    fn sql(&self, database: Option<&str>, sql: &str) -> Result<String, CliError> {
        let mut command = Command::new(&self.sql_command[0]);
        command.args(&self.sql_command[1..]);
        if self.system == System::Mysql {
            return output(command.args(database), sql, "mysql");
        }
        let database = database.unwrap_or("postgres");
        command.args(["-U", "reproit", "-d", database, "-X", "-q", "-A", "-t"]);
        command.args(["-v", "ON_ERROR_STOP=1", "-f", "-"]);
        output(&mut command, sql, "psql")
    }

    /// A session that runs `script` and keeps its locks until it is killed,
    /// once Postgres has granted them.
    fn hold(&self, database: &str, script: &str) -> Result<Child, CliError> {
        let mut command = Command::new(&self.sql_command[0]);
        command
            .args(&self.sql_command[1..])
            .args(["-U", "reproit", "-d", database, "-X", "-q"]);
        let io = |e: std::io::Error| CliError::io("psql", &e);
        let mut child = (command.stdin(Stdio::piped()).stdout(Stdio::null()))
            .stderr(Stdio::null())
            .spawn()
            .map_err(io)?;
        // The open stdin keeps the session and its transaction.
        let written = child
            .stdin
            .as_mut()
            .map(|stdin| stdin.write_all(script.as_bytes()));
        let granted = "SELECT count(*) FROM pg_locks WHERE locktype = 'relation' AND granted \
                       AND mode IN ('ExclusiveLock', 'AccessExclusiveLock') AND pid <> pg_backend_pid();";
        let started = Instant::now();
        while written.as_ref().is_some_and(Result::is_ok) && started.elapsed() <= READY_TIMEOUT {
            if self.sql(Some(database), granted)?.trim() != "0" {
                return Ok(child);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(CliError::Replay(
            "the lock of the pending call was not granted".into(),
        ))
    }

    fn redis(&self, script: &str) -> Result<(), CliError> {
        let mut command = Command::new(&self.redis_command[0]);
        let output = output(command.args(&self.redis_command[1..]), script, "redis-cli")?;
        let failed = |line: &&str| line.starts_with("ERR") || line.contains("(error)");
        match output.lines().find(failed) {
            Some(line) => Err(CliError::Replay(format!("redis-cli: {line}"))),
            None => Ok(()),
        }
    }

    fn alive(&self) -> Result<(), CliError> {
        let failed = |server: &str, e: CliError| CliError::Replay(format!("{server}: {e}"));
        self.sql(None, "SELECT 1;")
            .map_err(|e| failed(&self.system.to_string(), e))?;
        self.redis("PING\n").map_err(|e| failed("Redis", e))?;
        let mongo = self.mongodb.as_ref().map_or(Ok(()), mongodb::Mongo::alive);
        mongo.map_err(|e| failed("MongoDB", e))
    }

    /// A `DATABASE_URL` for `[seeded] migrate`.
    fn url(&self, database: &str) -> String {
        match (&self.database, self.system) {
            (address, System::Mysql) => mysql::url(address, database),
            (Address::Unix(socket), _) => {
                let dir = socket.parent().unwrap_or(socket).display();
                format!("postgresql://reproit@localhost/{database}?host={dir}")
            }
            (Address::Tcp(address), _) => format!("postgresql://reproit@{address}/{database}"),
        }
    }

    fn wait_ready(&self) -> Result<(), CliError> {
        let started = Instant::now();
        while started.elapsed() <= READY_TIMEOUT {
            if self.initialized() && self.alive().is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let (name, limit) = (product(self.system), READY_TIMEOUT);
        let reason = format!("the seeded {name} and Redis did not start within {limit:?}");
        Err(CliError::Replay(reason))
    }

    /// The image's first start runs a temporary server, then the real one:
    /// each logs that it is ready.
    fn initialized(&self) -> bool {
        let Some(logs) = &self.logs_command else {
            return true;
        };
        let (done, ready) = match self.system {
            System::Mysql => ("init process done", "ready for connections"),
            _ => ("init process complete", "ready to accept connections"),
        };
        let logs = Command::new(&logs[0]).args(&logs[1..]).output();
        logs.is_ok_and(|logs| {
            let text =
                String::from_utf8_lossy(&logs.stderr) + String::from_utf8_lossy(&logs.stdout);
            text.contains(done) && text.matches(ready).count() >= 2
        })
    }

    /// Stops the servers and gives how each local process ended.
    fn stop(&mut self) -> Vec<std::process::ExitStatus> {
        let _ = output(&mut self.stop_command, "", "stop");
        let end = |mut child: Child| (child.kill(), child.wait()).1.ok();
        self.processes.drain(..).filter_map(end).collect()
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The servers in containers. On Linux they listen on Unix sockets in a
/// mounted directory and have no network. Docker Desktop on macOS cannot
/// share a Unix socket with the host, so there they publish a loopback port.
fn run_containers(tool: &str, run: &Recorded, dir: TempDir) -> Result<Servers, CliError> {
    let (system, major) = (run.system, run.major.unwrap_or(DEFAULT_MAJOR));
    let name = format!("reproit-seeded-{}", app::random_token());
    let sql_suffix = system.to_string();
    let names = [sql_suffix.as_str(), "redis"].map(|suffix| format!("{name}-{suffix}"));
    let linux = cfg!(target_os = "linux");
    let exec = |container: &str, program: &str| argv(&[tool, "exec", "-i", container, program]);
    let mut redis_command = exec(&names[1], "redis-cli");
    if linux {
        redis_command.extend(argv(&["-s", "/sock/redis.sock"]));
    }
    let sql_command = match system {
        System::Mysql => mysql::client(tool, &names[0], linux),
        _ => exec(&names[0], "psql"),
    };
    let root = dir.path().to_owned();
    let mut stop_command = Command::new(tool);
    stop_command.args(["rm", "-f"]).args(&names);
    // Built first, so an error below still removes the containers.
    let mut servers = Servers {
        system,
        sql_command,
        redis_command,
        logs_command: Some(argv(&[tool, "logs", names[0].as_str()])),
        stop_command,
        processes: Vec::new(),
        mongodb: None,
        database: Address::Unix(PathBuf::new()),
        redis: Address::Unix(PathBuf::new()),
        _dir: dir,
    };
    // One container: its name suffix, its socket path inside the container,
    // its port, then the image and its arguments.
    let start = |suffix: &str, socket: &str, port: u16, image: &[&str]| -> Result<_, CliError> {
        let (container, sockets) = (format!("{name}-{suffix}"), root.join(suffix));
        std::fs::create_dir(&sockets).map_err(|e| CliError::io("seeded socket directory", &e))?;
        let mut command = Command::new(tool);
        command.args(["run", "-d", "--rm", "--name", container.as_str()]);
        command.args("-e POSTGRES_USER=reproit -e POSTGRES_HOST_AUTH_METHOD=trust".split(' '));
        command.args(["-e", "MYSQL_ALLOW_EMPTY_PASSWORD=yes"]);
        let (mount, file) = socket.rsplit_once('/').unwrap_or_default();
        if linux {
            // The container's server runs as another user, so it must create
            // its socket in the mounted directory.
            #[cfg(unix)]
            std::fs::set_permissions(&sockets, std::fs::Permissions::from_mode(0o777))
                .map_err(|e| CliError::io("seeded socket directory", &e))?;
            // `z` relabels the directory for SELinux hosts, so the container may
            // create its socket there. Other hosts ignore it.
            let volume = format!("{}:{mount}:z", sockets.display());
            command.args(["--network", "none", "-v", volume.as_str()]);
        } else {
            command.args(["-p", &format!("127.0.0.1::{port}")]);
        }
        output(command.args(image), "", &format!("{tool} run {}", image[0]))?;
        if linux {
            return Ok(Address::Unix(sockets.join(file)));
        }
        let (mut query, port) = (Command::new(tool), format!("{port}/tcp"));
        let text = output(query.args(["port", &container, &port]), "", "port")?;
        let address = text.lines().next().unwrap_or_default().trim().to_owned();
        Ok(Address::Tcp(address))
    };
    let postgres = format!("postgres:{major}-alpine {POSTGRES_FAST}");
    let (image, socket, port) = match system {
        System::Mysql => (mysql::image(linux), mysql::SOCKET, 3306),
        _ => (postgres, PG_SOCKET, 5432),
    };
    let image: Vec<&str> = image.split(' ').collect();
    servers.database = start(&sql_suffix, socket, port, &image)?;
    let mut redis = vec!["redis:7-alpine", "redis-server"];
    redis.extend(REDIS_ARGS);
    if linux {
        redis.extend("--port 0 --unixsocket /sock/redis.sock --unixsocketperm 777".split(' '));
    }
    servers.redis = start("redis", "/sock/redis.sock", 6379, &redis)?;
    Ok(servers)
}

/// Postgres and Redis from the `[seeded]` binaries, on Unix sockets only.
fn local(bin: &Path, redis_server: &Path, dir: TempDir) -> Result<Servers, CliError> {
    let path = dir.path().to_owned();
    let data = path.join("data");
    // Without `pg_ctl` Postgres could only be killed, which leaks its memory.
    let missing = ["initdb", "postgres", "pg_ctl", "psql"]
        .into_iter()
        .find(|p| !bin.join(p).is_file());
    if let Some(program) = missing {
        let reason = format!("[seeded] postgres has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
    let mut initdb = Command::new(bin.join("initdb"));
    initdb.arg("-D").arg(&data);
    initdb.args(["-U", "reproit", "--auth=trust", "-E", "UTF8", "--no-sync"]);
    output(&mut initdb, "", "initdb")?;
    let (mut redis, redis_address, redis_command) = local_redis(redis_server, &path)?;
    let mut postgres = Command::new(bin.join("postgres"));
    postgres.arg("-D").arg(&data).arg("-k").arg(&path);
    postgres.args(["-c", "listen_addresses="]);
    postgres.args(POSTGRES_FAST.split(' '));
    let log = |name: &str| log_file(&path, name);
    let (out, err) = (log("postgres.log")?, log("postgres.err")?);
    let postgres = postgres.stdout(out).stderr(err).spawn();
    let mut processes = vec![postgres.map_err(|e| CliError::Replay(format!("postgres: {e}")))?];
    let redis = redis.spawn().map(|redis| processes.push(redis));
    let mut stop_command = Command::new(bin.join("pg_ctl"));
    stop_command
        .args(["stop", "-m", "fast", "-w", "-D"])
        .arg(&data);
    let psql = bin.join("psql");
    let servers = Servers {
        system: System::Postgres,
        logs_command: None,
        stop_command,
        processes,
        mongodb: None,
        database: Address::Unix(path.join(".s.PGSQL.5432")),
        redis: redis_address,
        sql_command: argv(&[psql.as_os_str(), "-h".as_ref(), path.as_os_str()]),
        redis_command,
        _dir: dir,
    };
    // A Redis error drops `servers`, which stops Postgres.
    redis.map_err(|e| CliError::Replay(format!("redis-server: {e}")))?;
    Ok(servers)
}

/// The local Redis in `dir`: its command, its address, and its `redis-cli`.
fn local_redis(server: &Path, dir: &Path) -> Result<(Command, Address, Vec<OsString>), CliError> {
    let socket = dir.join("redis.sock");
    let mut redis = Command::new(server);
    redis.args(REDIS_ARGS).args(["--port", "0", "--unixsocket"]);
    let (out, err) = (log_file(dir, "redis.log")?, log_file(dir, "redis.err")?);
    redis.arg(&socket).stdout(out).stderr(err);
    let cli = server.with_file_name("redis-cli");
    let cli = argv(&[cli.as_os_str(), "-s".as_ref(), socket.as_os_str()]);
    Ok((redis, Address::Unix(socket), cli))
}

fn log_file(dir: &Path, name: &str) -> Result<Stdio, CliError> {
    let file = std::fs::File::create(dir.join(name)).map(Stdio::from);
    file.map_err(|e| CliError::io("seeded server log", &e))
}

fn argv<S: AsRef<OsStr>>(parts: &[S]) -> Vec<OsString> {
    parts.iter().map(|part| part.as_ref().to_owned()).collect()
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

/// Copies bytes between the app's Unix socket and a server, so the app
/// needs no network.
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

        /// The first failure on the way to the server, if any.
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
    /// fault: the server broke the connection. A read error on the app side
    /// and a write error are the end of the connection, as when the app
    /// process ends.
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

/// The product name of a seeded SQL system, as a message names it.
fn product(system: System) -> &'static str {
    if system == System::Mysql {
        "MySQL"
    } else {
        "Postgres"
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
