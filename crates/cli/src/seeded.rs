//! Seeded replay (decisions 94 to 97). Strict replay cannot prove a fix that
//! changes a database or cache call. Seeded replay runs the code against a
//! real temporary Postgres and Redis that hold what the capture read. Every
//! other call still comes from the recording.
//!
//! Flow: start the servers (Docker or Podman, else the `[seeded]` binaries).
//! Each run gets a new database and an empty Redis. The app starts in the
//! sandbox and reaches the servers only through relays on Unix sockets in
//! the replay directory. After its startup the CLI writes the recorded state,
//! then runs the operations, the ones that overlapped at the same time. A
//! capture with overlap runs `SEEDED_RUNS` times, and each run after the
//! first moves the calls whose live result differed (`Turns`, decision 178).

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::compare::{Comparison, ReplayEnd};
use reproit_engine::matcher::first_left;
use reproit_engine::seed::{Plan, Recorded, SCHEMA_QUERY, Schema, server_failure};
use reproit_engine::serve::{
    ENV_SEEDED_DATABASE, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS, SeededCall, SeededCalls, Unrecorded,
};
use reproit_engine::turns::Turns;
use reproit_record::limits::{SEEDED_RUNS, SEEDED_TIME};
use reproit_record::{Capture, OperationId, Verdict, config};

use crate::app::{self, Replay};
use crate::error::CliError;

const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The major version for a capture that does not name one.
const DEFAULT_MAJOR: u64 = 17;
/// A temporary database needs no durability, and replay runs faster without.
const POSTGRES_FAST: &str = "-c fsync=off -c synchronous_commit=off -c full_page_writes=off";
/// `redis-server` without persistence.
const REDIS_ARGS: [&str; 4] = ["--save", "", "--appendonly", "no"];

/// The verdict of seeded replay, with the end of the last run.
pub fn check(
    replay: &Replay,
    capture: &Capture,
) -> Result<(Option<ReplayEnd>, Comparison), CliError> {
    if cfg!(windows) {
        let detail = "seeded replay does not run on Windows (decision 97)";
        return Ok((None, verdict(Verdict::Unsupported, detail.into())));
    }
    let recorded = Recorded::of(capture);
    let major = recorded.major.unwrap_or(DEFAULT_MAJOR);
    let servers = Servers::start(&replay.project.config.seeded, major, true)?;
    // The schema command runs once, into the template every run copies.
    servers.psql("postgres", &format!("CREATE DATABASE {TEMPLATE};"))?;
    if let Some(command) = &replay.project.config.seeded.migrate {
        let mut migrate = app::shell(replay.project, command);
        migrate.env("DATABASE_URL", servers.url(TEMPLATE));
        output(&mut migrate, "", "[seeded] migrate")?;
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

/// The database that `[seeded] migrate` fills once and each run copies.
const TEMPLATE: &str = "seed_template";

fn verdict(verdict: Verdict, detail: String) -> Comparison {
    Comparison { verdict, detail }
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
    servers.psql("postgres", &create)?;
    servers.redis("FLUSHALL\n")?;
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
    };
    let (end, comparison, _) = replay.run(capture, Some(&mut run))?;
    let Run {
        seeded,
        calls,
        fault,
        ..
    } = run;
    // The app sees a failed server as an error of its own, so the verdict
    // would be about the code. Check the servers before any verdict.
    if let Some(cause) = outage(fault, servers.alive(), &calls.calls) {
        return Err(CliError::Replay(cause));
    }
    turns.learn(&calls.calls);
    let incomplete = match seeded {
        Some(Err(reason)) => return Err(CliError::Replay(format!("seeded replay: {reason}"))),
        _ if calls.overflow => Some("the replay made more live calls than the seeded limit".into()),
        Some(Ok((schema, plan))) => plan.incomplete(&schema, &calls.calls),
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
        // can print the `port --answer` command for it.
        (Some(found), _) => {
            let detail = found.reason.clone();
            let end = if found.unrecorded.is_some() {
                ReplayEnd::Diverged(found)
            } else {
                end
            };
            (end, verdict(Verdict::Incomplete, detail))
        }
        (None, Some(id)) => (end, verdict(Verdict::Diverged, format!("{STALLED} ({id})"))),
        (None, None) => (end, comparison),
    };
    Ok(name_first_left(capture, &calls.calls, end, comparison))
}

/// Why a seeded run proves nothing about the code, when its servers or the
/// connections to them failed (decision 183): a relay could not reach a
/// server, a server stopped answering, or a live call failed on its
/// connection.
fn outage(
    relay_fault: Option<String>,
    alive: Result<(), CliError>,
    calls: &[SeededCall],
) -> Option<String> {
    let cause = relay_fault
        .or_else(|| alive.err().map(|error| error.to_string()))
        .or_else(|| server_failure(calls))?;
    Some(format!(
        "the seeded database or cache failed during the run, so the run proves nothing \
         about the code: {cause}. Check that the CLI can reach the containers that it \
         starts (a CLI in a container that uses the host's Docker socket cannot reach their \
         sockets), or set [seeded] postgres and redis in reproit.toml"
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
    let held = |u: &Unrecorded| {
        let key = u.call.key();
        let mut effects = capture.operations().flat_map(|op| &op.effects);
        effects.any(|e| e.call_key == key)
    };
    let (detail, reason) = (&comparison.detail, &left.reason);
    comparison.detail = format!("{detail}\nreplay first left the recording at {reason}");
    if stop.is_none_or(held) {
        return (ReplayEnd::Diverged(left), comparison);
    }
    (end, comparison)
}

const STALLED: &str = "seeded replay could not keep the recorded order of the overlapping requests";

/// One seeded run (decisions 94 and 95): what a replay needs besides the
/// recording. The relays, then the state it wrote and saw.
pub struct Run<'a> {
    servers: &'a Servers,
    recorded: &'a Recorded,
    database: String,
    #[cfg(unix)]
    relays: Vec<relay::Relay>,
    /// What `seed` wrote, or why it failed.
    seeded: Option<Result<(Schema, Plan), String>>,
    calls: SeededCalls,
    /// The order of the live state calls in this run (`Turns::order`).
    order: Vec<(OperationId, usize)>,
    /// The first failure of a relay to reach a server.
    fault: Option<String>,
}

impl Run<'_> {
    /// Starts the relays to the servers in the replay directory, and gives
    /// the app's seeded environment.
    pub fn prepare(&mut self, dir: &Path) -> Result<Vec<(&'static str, String)>, String> {
        let postgres = dir.join("pg");
        std::fs::create_dir(&postgres).map_err(|e| e.to_string())?;
        let redis = dir.join("redis.sock");
        #[cfg(unix)]
        {
            let socket = postgres.join(".s.PGSQL.5432");
            let pg = relay::Relay::start("Postgres", &socket, &self.servers.postgres);
            let redis_relay = relay::Relay::start("Redis", &redis, &self.servers.redis)?;
            self.relays.extend([pg?, redis_relay]);
        }
        let text = |path: &Path| path.to_string_lossy().into_owned();
        Ok(vec![
            (ENV_SEEDED_POSTGRES, text(&postgres)),
            (ENV_SEEDED_DATABASE, self.database.clone()),
            (ENV_SEEDED_REDIS, text(&redis)),
        ])
    }

    /// Writes the recorded state, after the app's startup made the schema.
    pub fn seed(&mut self) -> Result<(), String> {
        let psql = |sql: &str| self.servers.psql(&self.database, sql);
        let seeded = psql(SCHEMA_QUERY).and_then(|text| {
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
            Ok((schema, plan))
        });
        let seeded = seeded.map_err(|e| e.to_string());
        let result = seeded.as_ref().map(|_| ()).map_err(Clone::clone);
        self.seeded = Some(seeded);
        result
    }

    /// The order of the live state calls in this run.
    pub fn order(&self) -> Vec<(OperationId, usize)> {
        self.order.clone()
    }

    /// Takes the live calls of the replay when it ends.
    pub fn finish(&mut self, calls: SeededCalls) {
        self.calls = calls;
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

enum Hosted {
    /// `docker` or `podman`, with the Postgres and Redis container names.
    Containers(String, [String; 2]),
    /// The `[seeded]` server processes, and `pg_ctl stop`: a killed Postgres
    /// keeps its shared memory, and macOS allows only 32 segments.
    Local(Vec<Child>, Command),
}

/// The temporary Postgres and Redis. Dropping them stops them.
struct Servers {
    hosted: Hosted,
    postgres: Address,
    redis: Address,
    /// The `psql` and `redis-cli` command lines that reach the servers.
    psql_command: Vec<OsString>,
    redis_command: Vec<OsString>,
    _dir: tempfile::TempDir,
}

impl Servers {
    /// Containers when `containers` allows them and Docker or Podman runs,
    /// else the `[seeded]` binaries.
    fn start(seeded: &config::Seeded, major: u64, containers: bool) -> Result<Servers, CliError> {
        let dir = tempfile::Builder::new().prefix("reproit-seeded-").tempdir();
        let dir = dir.map_err(|e| CliError::io("temporary directory", &e))?;
        let info = ["info", "--format", "{{.ServerVersion}}"];
        let runs =
            |tool: &&str| containers && output(Command::new(tool).args(info), "", tool).is_ok();
        let tool = ["docker", "podman"].into_iter().find(runs);
        let servers = match (tool, &seeded.postgres, &seeded.redis) {
            (Some(tool), _, _) => run_containers(tool, major, dir)?,
            (None, Some(bin), Some(redis)) => local(bin, redis, dir)?,
            _ => {
                let reason = "seeded replay needs Docker or Podman, or [seeded] postgres and \
                              redis in reproit.toml";
                return Err(CliError::Replay(reason.into()));
            }
        };
        servers.wait_ready()?;
        Ok(servers)
    }

    fn psql(&self, database: &str, sql: &str) -> Result<String, CliError> {
        let mut command = Command::new(&self.psql_command[0]);
        command.args(&self.psql_command[1..]);
        command.args(["-U", "reproit", "-d", database, "-X", "-q", "-A", "-t"]);
        command.args(["-v", "ON_ERROR_STOP=1", "-f", "-"]);
        output(&mut command, sql, "psql")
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

    /// `Ok` when both servers still answer.
    fn alive(&self) -> Result<(), CliError> {
        let postgres = self.psql("postgres", "SELECT 1;");
        let postgres = postgres.map_err(|e| CliError::Replay(format!("Postgres: {e}")));
        postgres?;
        let redis = self.redis("PING\n");
        redis.map_err(|e| CliError::Replay(format!("Redis: {e}")))
    }

    /// A `DATABASE_URL` for `[seeded] migrate`.
    fn url(&self, database: &str) -> String {
        match &self.postgres {
            Address::Unix(socket) => {
                let dir = socket.parent().unwrap_or(socket).display();
                format!("postgresql://reproit@localhost/{database}?host={dir}")
            }
            Address::Tcp(address) => format!("postgresql://reproit@{address}/{database}"),
        }
    }

    fn wait_ready(&self) -> Result<(), CliError> {
        let started = Instant::now();
        while started.elapsed() <= READY_TIMEOUT {
            let redis_ready = || self.redis("PING\n").is_ok();
            if self.initialized() && self.psql("postgres", "SELECT 1;").is_ok() && redis_ready() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let reason =
            format!("the seeded Postgres and Redis did not start within {READY_TIMEOUT:?}");
        Err(CliError::Replay(reason))
    }

    /// The image's first start runs a temporary server, then the real one:
    /// each logs that it is ready.
    fn initialized(&self) -> bool {
        let Hosted::Containers(tool, names) = &self.hosted else {
            return true;
        };
        let logs = Command::new(tool).arg("logs").arg(&names[0]).output();
        logs.is_ok_and(|logs| {
            let text =
                String::from_utf8_lossy(&logs.stderr) + String::from_utf8_lossy(&logs.stdout);
            text.contains("init process complete")
                && text.matches("ready to accept connections").count() >= 2
        })
    }

    /// Stops the servers and gives how each local process ended.
    fn stop(&mut self) -> Vec<std::process::ExitStatus> {
        let end = |mut child: Child| (child.kill(), child.wait()).1.ok();
        match &mut self.hosted {
            Hosted::Containers(tool, names) => {
                let _ = output(Command::new(tool).args(["rm", "-f"]).args(names), "", "rm");
                Vec::new()
            }
            Hosted::Local(processes, stop_postgres) => {
                let _ = output(stop_postgres, "", "pg_ctl");
                processes.drain(..).filter_map(end).collect()
            }
        }
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Postgres and Redis in containers. On Linux they listen on Unix sockets in
/// a mounted directory and have no network. Docker Desktop on macOS cannot
/// share a Unix socket with the host, so there they publish a loopback port.
fn run_containers(tool: &str, major: u64, dir: tempfile::TempDir) -> Result<Servers, CliError> {
    let name = format!("reproit-seeded-{}", app::random_token());
    let names = ["pg", "redis"].map(|suffix| format!("{name}-{suffix}"));
    let linux = cfg!(target_os = "linux");
    let exec = |container: &str, program: &str| argv(&[tool, "exec", "-i", container, program]);
    let mut redis_command = exec(&names[1], "redis-cli");
    if linux {
        redis_command.extend(argv(&["-s", "/sock/redis.sock"]));
    }
    let root = dir.path().to_owned();
    // Built first, so an error below still removes the containers.
    let mut servers = Servers {
        psql_command: exec(&names[0], "psql"),
        redis_command,
        hosted: Hosted::Containers(tool.to_owned(), names),
        postgres: Address::Unix(PathBuf::new()),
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
    let postgres: Vec<&str> = postgres.split(' ').collect();
    servers.postgres = start("pg", "/var/run/postgresql/.s.PGSQL.5432", 5432, &postgres)?;
    let mut redis = vec!["redis:7-alpine", "redis-server"];
    redis.extend(REDIS_ARGS);
    if linux {
        redis.extend("--port 0 --unixsocket /sock/redis.sock --unixsocketperm 777".split(' '));
    }
    servers.redis = start("redis", "/sock/redis.sock", 6379, &redis)?;
    Ok(servers)
}

/// Postgres and Redis from the `[seeded]` binaries, on Unix sockets only.
fn local(bin: &Path, redis_server: &Path, dir: tempfile::TempDir) -> Result<Servers, CliError> {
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
    let log = |name: &str| {
        let file = std::fs::File::create(path.join(name)).map(Stdio::from);
        file.map_err(|e| CliError::io("seeded server log", &e))
    };
    let socket = path.join("redis.sock");
    let mut redis = Command::new(redis_server);
    redis.args(REDIS_ARGS).args(["--port", "0", "--unixsocket"]);
    let (out, err) = (log("redis.log")?, log("redis.err")?);
    redis.arg(&socket).stdout(out).stderr(err);
    let mut postgres = Command::new(bin.join("postgres"));
    postgres.arg("-D").arg(&data).arg("-k").arg(&path);
    postgres.args(["-c", "listen_addresses="]);
    postgres.args(POSTGRES_FAST.split(' '));
    let (out, err) = (log("postgres.log")?, log("postgres.err")?);
    let postgres = postgres.stdout(out).stderr(err).spawn();
    let mut processes = vec![postgres.map_err(|e| CliError::Replay(format!("postgres: {e}")))?];
    let redis = redis.spawn().map(|redis| processes.push(redis));
    let mut stop = Command::new(bin.join("pg_ctl"));
    stop.args(["stop", "-m", "fast", "-w", "-D"]).arg(&data);
    let (psql, redis_cli) = (bin.join("psql"), redis_server.with_file_name("redis-cli"));
    let servers = Servers {
        hosted: Hosted::Local(processes, stop),
        postgres: Address::Unix(path.join(".s.PGSQL.5432")),
        redis: Address::Unix(socket.clone()),
        psql_command: argv(&[psql.as_os_str(), "-h".as_ref(), path.as_os_str()]),
        redis_command: argv(&[redis_cli.as_os_str(), "-s".as_ref(), socket.as_os_str()]),
        _dir: dir,
    };
    // A Redis error drops `servers`, which stops Postgres.
    redis.map_err(|e| CliError::Replay(format!("redis-server: {e}")))?;
    Ok(servers)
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
    /// threads. The app sees such a failure as an error of its own, so the
    /// run must report it apart (decision 183).
    #[derive(Clone, Default)]
    pub struct Fault(Arc<Mutex<Option<String>>>);

    impl Fault {
        fn record(&self, text: String) {
            if let Ok(mut slot) = self.0.lock() {
                slot.get_or_insert(text);
            }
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
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((client, _)) if active.load(Ordering::Relaxed) < 2 * RELAYED => {
                            let _ = client.set_nonblocking(false);
                            if let Err(error) = pipe(client, &to, &active, &found, &server) {
                                found.record(format!("cannot reach the seeded {server}: {error}"));
                            }
                        }
                        Ok(_) => found.record(format!(
                            "the app opened more than {RELAYED} connections to the seeded \
                             {server} at once"
                        )),
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => {
                            found.record(format!("the relay to the seeded {server}: {error}"));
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
            self.fault.0.lock().ok()?.clone()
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
                            fault.record(format!("the seeded {name} broke a connection: {error}"));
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
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn capture() -> Capture {
        let outcome = json!({"status": 200, "headers": [], "body": {"encoding": "empty"},
            "body_digest": "sha256:0", "error": null});
        let origin = |name: &str| json!({"name": name, "table": "items", "column": name});
        let rows = json!([{"id": 1, "name": "widget", "stock": 4}, {"id": 2, "name": "gizmo", "stock": 0}]);
        let read = json!({"seq": 0, "kind": "database", "call_key": "k",
            "call": {"sql": "SELECT id, name, stock FROM items WHERE id <= $1", "params": [2]},
            "result": {"ok": {"rows": rows, "origins": [origin("id"), origin("name"), origin("stock")]}}});
        let session = json!({"seq": 1, "kind": "cache", "call_key": "k",
            "call": {"command": "GET", "args": ["session:1"]}, "result": {"ok": "7"}});
        let operation = |id: &str, kind: &str, effects: Value| {
            json!({"id": id, "name": id,
            "parent": null, "kind": kind, "input": {}, "effects": effects, "outcome": outcome})
        };
        let mut target = operation("h1", "task", json!([read, session]));
        target["input"] = json!({});
        serde_json::from_value(json!({"id": "f-1", "label": "failure", "revision": "abcdef0",
            "runtime": "test", "sdk_version": "0", "request_id": null, "captured_at_ms": 0,
            "replayability": {"state": "complete"}, "startup": operation("startup", "startup", json!([])),
            "prefix": [], "target": target, "expected": outcome, "children": [], "ported": null}))
        .unwrap()
    }

    fn run(command: &mut Command) -> String {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Seeds a database that the startup already filled, then reads it back
    /// through the relays the app would use.
    fn seeds_and_relays(servers: &Servers) {
        servers.psql("postgres", "CREATE DATABASE t;").unwrap();
        let schema_sql = "CREATE TABLE items (id bigserial PRIMARY KEY, name text NOT NULL, \
            stock integer NOT NULL, note text NOT NULL); \
            INSERT INTO items (name, stock, note) VALUES ('startup', 99, 'from startup');";
        servers.psql("t", schema_sql).unwrap();
        let schema = Schema::parse(&servers.psql("t", SCHEMA_QUERY).unwrap()).unwrap();
        let plan = Recorded::of(&capture()).plan(&schema);
        assert_eq!(plan.incomplete, None);
        servers.psql("t", &plan.sql).unwrap();
        servers.redis(&plan.redis).unwrap();
        let rows = servers
            .psql("t", "SELECT id, name, stock, note FROM items ORDER BY id;")
            .unwrap();
        // The recorded row replaces the startup row, and the column no read
        // returned keeps the startup value (an upsert writes only what it has).
        assert_eq!(rows.trim(), "1|widget|4|from startup\n2|gizmo|0|");
        let next = servers.psql(
            "t",
            "INSERT INTO items (name, stock, note) VALUES ('n', 1, '') RETURNING id;",
        );
        assert_eq!(next.unwrap().trim(), "3");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("pg")).unwrap();
        let _pg = relay::Relay::start(
            "Postgres",
            &dir.path().join("pg/.s.PGSQL.5432"),
            &servers.postgres,
        )
        .unwrap();
        let _redis =
            relay::Relay::start("Redis", &dir.path().join("redis.sock"), &servers.redis).unwrap();
        if Command::new("psql").arg("--version").output().is_ok() {
            let count = run(Command::new("psql")
                .arg("-h")
                .arg(dir.path().join("pg"))
                .args([
                    "-U",
                    "reproit",
                    "-d",
                    "t",
                    "-At",
                    "-c",
                    "SELECT count(*) FROM items",
                ]));
            assert_eq!(count, "3");
        }
        // Redis takes inline commands, so this check needs no client program.
        let socket = dir.path().join("redis.sock");
        let mut redis = std::os::unix::net::UnixStream::connect(socket).unwrap();
        redis.write_all(b"GET session:1\r\n").unwrap();
        let mut reply = [0_u8; 7];
        std::io::Read::read_exact(&mut redis, &mut reply).unwrap();
        assert_eq!(&reply, b"$1\r\n7\r\n");
    }

    /// Trial 11: seeded replay ran a changed cache write live, then stopped
    /// at a read that the capture holds, and the output named only the read
    /// ("the app made it once more"). The changed write is the cause.
    #[test]
    fn an_unproven_run_names_the_first_call_that_left_the_recording() {
        use reproit_engine::serve::Divergence;
        use reproit_record::Call;

        let mut capture = capture();
        for effect in &mut capture.target.effects {
            effect.call_key = effect.call.key();
        }
        let id = capture.target.id.clone();
        let read = capture.target.effects[0].call.clone();
        let args = vec![json!("session:1"), json!("8")];
        let write = Call::Cache {
            command: "SET".into(),
            args,
        };
        let live = |seq, call: &Call| SeededCall {
            operation_id: id.clone(),
            seq,
            call: call.clone(),
            result: json!({"ok": "OK"}),
        };
        let calls = [live(0, &read), live(1, &write), live(2, &read)];
        let operation = id.clone();
        let stop = Unrecorded {
            operation,
            call: read,
            table: None,
        };
        let reason = "the read".to_owned();
        let unrecorded = Some(stop);
        let end = ReplayEnd::Diverged(Divergence { reason, unrecorded });
        let incomplete = verdict(Verdict::Incomplete, "the read".into());
        let (named, comparison) = name_first_left(&capture, &calls, end.clone(), incomplete);
        assert_eq!(named.unrecorded().map(|u| &u.call), Some(&write));
        let first = "the read\nreplay first left the recording at cache SET [\"session:1\",\"8\"]";
        assert!(
            comparison.detail.starts_with(first),
            "{}",
            comparison.detail
        );
        // A proven verdict stays as it is.
        let fixed = verdict(Verdict::Fixed, "fixed".into());
        let (_, same) = name_first_left(&capture, &calls, end, fixed.clone());
        assert_eq!(same, fixed);
    }

    /// Waits a bounded time for the relay to record a fault.
    fn fault_of(relay: &relay::Relay) -> Option<String> {
        for _ in 0..200 {
            if let Some(fault) = relay.fault() {
                return Some(fault);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// Opens one app connection through a new relay to `to`, and gives the
    /// fault that the relay records.
    fn connect_through_relay(to: &Address) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("relay.sock");
        let relay = relay::Relay::start("Postgres", &socket, to).unwrap();
        let mut app = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        let _ = app.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f");
        let mut reply = Vec::new();
        let _ = std::io::Read::read_to_end(&mut app, &mut reply);
        fault_of(&relay)
    }

    /// Trial 12: the CLI in a container could not reach the sockets of the
    /// seeded containers. The app got `ECONNRESET`, and the run gave
    /// `different_failure`, a verdict about the code.
    #[test]
    fn a_relay_that_cannot_reach_its_server_records_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let gone = Address::Unix(dir.path().join("no-server.sock"));
        let fault = connect_through_relay(&gone).expect("a fault");
        assert!(
            fault.contains("cannot reach the seeded Postgres"),
            "{fault}"
        );
    }

    #[test]
    fn an_outage_is_an_error_and_never_a_verdict() {
        let reset = SeededCall {
            operation_id: OperationId::startup(),
            seq: 0,
            call: reproit_record::Call::Database {
                sql: "SELECT 1".into(),
                params: Vec::new(),
            },
            result: json!({"error": {"name": "Error", "message": "read ECONNRESET",
                "code": "ECONNRESET"}}),
        };
        let down = Err(CliError::Replay("psql failed".into()));
        for (fault, alive, calls, cause) in [
            (
                Some("cannot reach".to_owned()),
                Ok(()),
                &[][..],
                "cannot reach",
            ),
            (None, down, &[][..], "psql failed"),
            (
                None,
                Ok(()),
                std::slice::from_ref(&reset),
                "read ECONNRESET",
            ),
        ] {
            let text = outage(fault, alive, calls).expect("an outage");
            assert!(text.contains(cause), "{text}");
            assert!(text.contains("proves nothing about the code"), "{text}");
        }
        let mut sql_error = reset.clone();
        sql_error.result = json!({"error": {"code": "23505", "message": "duplicate key"}});
        assert_eq!(outage(None, Ok(()), &[sql_error]), None);
    }

    /// Stops the servers, as when the temporary database dies during a run.
    /// The run must then fail as an outage.
    fn a_stopped_server_is_an_outage(servers: &mut Servers) {
        servers.stop();
        let cause = outage(None, servers.alive(), &[]).expect("an outage");
        assert!(cause.contains("Postgres"), "{cause}");
        let fault = connect_through_relay(&servers.postgres).expect("a fault");
        assert!(fault.contains("seeded Postgres"), "{fault}");
    }

    #[test]
    fn container_servers_seed_and_relay() {
        match Servers::start(&config::Seeded::default(), DEFAULT_MAJOR, true) {
            Ok(mut servers) => {
                seeds_and_relays(&servers);
                a_stopped_server_is_an_outage(&mut servers);
            }
            Err(error) if error.to_string().contains("needs Docker") => {
                eprintln!("skipped: no Docker or Podman");
            }
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn a_postgres_directory_needs_pg_ctl() {
        let bin = tempfile::tempdir().unwrap();
        for program in ["initdb", "postgres", "psql"] {
            std::fs::write(bin.path().join(program), "").unwrap();
        }
        let seeded = config::Seeded {
            postgres: Some(bin.path().into()),
            redis: Some(bin.path().join("redis-server")),
            migrate: None,
        };
        let Err(error) = Servers::start(&seeded, DEFAULT_MAJOR, false) else {
            panic!("a directory without pg_ctl must be refused");
        };
        assert!(error.to_string().contains("no pg_ctl"), "{error}");
    }

    #[test]
    fn local_servers_seed_and_relay() {
        let (Ok(bin), Ok(redis)) = (
            std::env::var("REPROIT_TEST_PG_BIN"),
            std::env::var("REPROIT_TEST_REDIS"),
        ) else {
            eprintln!("skipped: set REPROIT_TEST_PG_BIN and REPROIT_TEST_REDIS to local binaries");
            return;
        };
        let seeded = config::Seeded {
            postgres: Some(bin.into()),
            redis: Some(redis.into()),
            migrate: None,
        };
        let mut servers = Servers::start(&seeded, DEFAULT_MAJOR, false).unwrap();
        seeds_and_relays(&servers);
        // A clean stop, not a kill, so Postgres frees its shared memory.
        let ended = servers.stop();
        assert!(ended[0].success(), "postgres ended with {}", ended[0]);
    }
}
