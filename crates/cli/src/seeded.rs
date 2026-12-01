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
//! capture with overlap runs `SEEDED_RUNS` times.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reproit_engine::compare::{Comparison, compare};
use reproit_engine::seed::{Plan, Recorded, SCHEMA_QUERY, Schema};
use reproit_engine::serve::{
    ENV_SEEDED_DATABASE, ENV_SEEDED_POSTGRES, ENV_SEEDED_REDIS, SeededCalls,
};
use reproit_record::limits::{SEEDED_RUNS, SEEDED_TIME};
use reproit_record::{Capture, OperationKind, Verdict, config};

use crate::app::{self, ReplayOptions, Seeding};
use crate::config::Project;
use crate::error::CliError;

const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The major version for a capture that does not name one.
const DEFAULT_MAJOR: u64 = 17;

/// The verdict of seeded replay for one capture.
pub fn check(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
) -> Result<Comparison, CliError> {
    if cfg!(windows) {
        let detail = "seeded replay does not run on Windows (decision 97)".to_owned();
        return Ok(Comparison {
            verdict: Verdict::Unsupported,
            detail,
        });
    }
    let recorded = Recorded::of(capture);
    let major = recorded.major.unwrap_or(DEFAULT_MAJOR);
    let servers = Servers::start(&project.config.seeded, major, true)?;
    let runs = if overlaps(capture) { SEEDED_RUNS } else { 1 };
    let started = Instant::now();
    let mut passed = 0;
    let mut last = None;
    while passed < runs && started.elapsed() < SEEDED_TIME {
        let comparison = one_run(project, capture, options, &servers, &recorded, passed)?;
        if !matches!(comparison.verdict, Verdict::Fixed | Verdict::Same) {
            let detail = format!(
                "{} (seeded run {} of {runs})",
                comparison.detail,
                passed + 1
            );
            return Ok(Comparison {
                detail,
                ..comparison
            });
        }
        passed += 1;
        last = Some(comparison);
    }
    let last = last.ok_or_else(|| CliError::Replay("seeded replay ran out of time".into()))?;
    let detail = match passed {
        1 => format!("{} (seeded)", last.detail),
        _ if passed == runs => format!("{} (seeded, all {runs} runs)", last.detail),
        _ => format!(
            "{} (seeded, {passed} of {runs} runs in the {} s limit)",
            last.detail,
            SEEDED_TIME.as_secs()
        ),
    };
    Ok(Comparison { detail, ..last })
}

/// True when two operations that replay runs overlapped in the recording.
fn overlaps(capture: &Capture) -> bool {
    let driven = capture
        .prefix
        .iter()
        .filter(|op| op.kind() != OperationKind::Task);
    let spans: Vec<_> = driven
        .chain([&capture.target])
        .filter_map(|op| op.span)
        .collect();
    spans
        .iter()
        .enumerate()
        .any(|(i, a)| spans[i + 1..].iter().any(|b| a.overlaps(*b)))
}

fn one_run(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
    servers: &Servers,
    recorded: &Recorded,
    index: usize,
) -> Result<Comparison, CliError> {
    let database = format!("run{index}");
    servers.psql("postgres", &format!("CREATE DATABASE {database};"))?;
    servers.redis("FLUSHALL\n")?;
    if let Some(command) = &project.config.seeded.migrate {
        migrate(project, command, &servers.url(&database))?;
    }
    let run = Run {
        servers,
        recorded,
        database,
        state: Mutex::new(RunState::default()),
    };
    let (end, _) = app::replay_with(project, capture, options, Some(&run))?;
    let state = run.state.into_inner().unwrap_or_default();
    if let Some(reason) = state.failure {
        return Err(CliError::Replay(format!("seeded replay: {reason}")));
    }
    let comparison = compare(capture, &end, &project.config.compare.ignore);
    if matches!(comparison.verdict, Verdict::Diverged | Verdict::Unsupported) {
        return Ok(comparison);
    }
    let calls = &state.calls;
    let incomplete = match &state.schema {
        _ if calls.overflow => Some("the replay made more live calls than the seeded limit".into()),
        Some(schema) => state.plan.incomplete(schema, &calls.calls),
        None => None,
    };
    Ok(match incomplete {
        Some(detail) => Comparison {
            verdict: Verdict::Incomplete,
            detail,
        },
        None => comparison,
    })
}

/// Runs `[seeded] migrate` against the new database.
fn migrate(project: &Project, command: &str, url: &str) -> Result<(), CliError> {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let output = Command::new(shell)
        .args([flag, command])
        .current_dir(&project.root)
        .env("DATABASE_URL", url)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| CliError::Replay(format!("cannot run [seeded] migrate: {e}")))?;
    checked(&output, "[seeded] migrate").map(drop)
}

/// One seeded run: the relays, then the state it wrote and saw.
struct Run<'a> {
    servers: &'a Servers,
    recorded: &'a Recorded,
    database: String,
    state: Mutex<RunState>,
}

#[derive(Default)]
struct RunState {
    #[cfg(unix)]
    relays: Vec<relay::Relay>,
    schema: Option<Schema>,
    plan: Plan,
    calls: SeededCalls,
    failure: Option<String>,
}

impl Seeding for Run<'_> {
    fn prepare(&self, dir: &Path) -> Result<Vec<(&'static str, String)>, String> {
        let postgres = dir.join("pg");
        std::fs::create_dir(&postgres).map_err(|e| e.to_string())?;
        let redis = dir.join("redis.sock");
        #[cfg(unix)]
        {
            let mut state = self.state.lock().map_err(|_| "seeded state lock")?;
            let pg_socket = postgres.join(".s.PGSQL.5432");
            state
                .relays
                .push(relay::Relay::start(&pg_socket, &self.servers.postgres)?);
            state
                .relays
                .push(relay::Relay::start(&redis, &self.servers.redis)?);
        }
        let text = |path: &Path| path.to_string_lossy().into_owned();
        Ok(vec![
            (ENV_SEEDED_POSTGRES, text(&postgres)),
            (ENV_SEEDED_DATABASE, self.database.clone()),
            (ENV_SEEDED_REDIS, text(&redis)),
        ])
    }

    fn seed(&self) -> Result<(), String> {
        let seeded = (|| {
            let schema = Schema::parse(&self.servers.psql(&self.database, SCHEMA_QUERY)?)
                .map_err(CliError::Replay)?;
            let plan = self.recorded.plan(&schema);
            self.servers.psql(&self.database, &plan.sql)?;
            if !plan.redis.is_empty() {
                self.servers.redis(&plan.redis)?;
            }
            Ok::<_, CliError>((schema, plan))
        })();
        let mut state = self.state.lock().map_err(|_| "seeded state lock")?;
        match seeded {
            Ok((schema, plan)) => {
                (state.schema, state.plan) = (Some(schema), plan);
                Ok(())
            }
            Err(error) => {
                state.failure = Some(error.to_string());
                Err(error.to_string())
            }
        }
    }

    fn finish(&self, calls: SeededCalls) {
        if let Ok(mut state) = self.state.lock() {
            state.calls = calls;
            #[cfg(unix)]
            state.relays.clear();
        }
    }
}

/// Where a server listens.
#[derive(Clone, Debug)]
pub enum Address {
    Unix(PathBuf),
    Tcp(String),
}

/// The temporary Postgres and Redis. Dropping them stops them.
struct Servers {
    /// `docker` or `podman`, with the container names, or the local programs.
    how: How,
    postgres: Address,
    redis: Address,
    _dir: tempfile::TempDir,
}

enum How {
    Containers {
        tool: String,
        postgres: String,
        redis: String,
    },
    Local {
        bin: PathBuf,
        redis_cli: PathBuf,
        children: Vec<Child>,
    },
}

impl Servers {
    /// Containers when `containers` allows them and Docker or Podman runs,
    /// else the `[seeded]` binaries.
    fn start(seeded: &config::Seeded, major: u64, containers: bool) -> Result<Servers, CliError> {
        let dir = tempfile::Builder::new()
            .prefix("reproit-seeded-")
            .tempdir()
            .map_err(|e| CliError::io("temporary directory", &e))?;
        let tool = ["docker", "podman"]
            .into_iter()
            .filter(|_| containers)
            .find(|tool| {
                let info = ["info", "--format", "{{.ServerVersion}}"];
                let status = quiet(Command::new(tool).args(info)).status();
                status.is_ok_and(|status| status.success())
            });
        let servers = match (tool, seeded) {
            (Some(tool), _) => run_containers(tool, major, dir)?,
            (None, seeded) => match (&seeded.postgres, &seeded.redis) {
                (Some(bin), Some(redis)) => local(bin, redis, dir)?,
                _ => {
                    return Err(CliError::Replay(
                        "seeded replay needs Docker or Podman, or [seeded] postgres and redis \
                         in reproit.toml"
                            .into(),
                    ));
                }
            },
        };
        servers.wait_ready()?;
        Ok(servers)
    }

    fn psql(&self, database: &str, sql: &str) -> Result<String, CliError> {
        let flags = ["-U", "reproit", "-d", database, "-X", "-q", "-A", "-t"];
        let mut command = match &self.how {
            How::Containers { tool, postgres, .. } => {
                let mut command = Command::new(tool);
                command.args(["exec", "-i", postgres.as_str(), "psql"]);
                command
            }
            How::Local { bin, .. } => {
                let mut command = Command::new(bin.join("psql"));
                if let Address::Unix(socket) = &self.postgres {
                    command.arg("-h").arg(socket.parent().unwrap_or(socket));
                }
                command
            }
        };
        command
            .args(flags)
            .args(["-v", "ON_ERROR_STOP=1", "-f", "-"]);
        piped(command, sql, "psql")
    }

    fn redis(&self, script: &str) -> Result<(), CliError> {
        let command = match &self.how {
            How::Containers { tool, redis, .. } => {
                let mut command = Command::new(tool);
                command.args(["exec", "-i", redis.as_str(), "redis-cli"]);
                if cfg!(target_os = "linux") {
                    command.args(["-s", "/sock/redis.sock"]);
                }
                command
            }
            How::Local { redis_cli, .. } => {
                let mut command = Command::new(redis_cli);
                if let Address::Unix(socket) = &self.redis {
                    command.arg("-s").arg(socket);
                }
                command
            }
        };
        let output = piped(command, script, "redis-cli")?;
        match output
            .lines()
            .find(|line| line.starts_with("ERR") || line.contains("(error)"))
        {
            Some(line) => Err(CliError::Replay(format!("redis-cli: {line}"))),
            None => Ok(()),
        }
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
        loop {
            let initialized = match &self.how {
                How::Containers { tool, postgres, .. } => {
                    let logs = Command::new(tool)
                        .args(["logs", postgres.as_str()])
                        .output();
                    // The image's first start runs a temporary server, then the
                    // real one: each logs that it is ready.
                    logs.is_ok_and(|logs| {
                        let text = String::from_utf8_lossy(&logs.stderr)
                            + String::from_utf8_lossy(&logs.stdout);
                        text.contains("init process complete")
                            && text.matches("ready to accept connections").count() >= 2
                    })
                }
                How::Local { .. } => true,
            };
            if initialized
                && self.psql("postgres", "SELECT 1;").is_ok()
                && self.redis("PING\n").is_ok()
            {
                return Ok(());
            }
            if started.elapsed() > READY_TIMEOUT {
                return Err(CliError::Replay(format!(
                    "the seeded Postgres and Redis did not start within {READY_TIMEOUT:?}"
                )));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        match &mut self.how {
            How::Containers {
                tool,
                postgres,
                redis,
            } => {
                let remove = ["rm", "-f", postgres.as_str(), redis.as_str()];
                let _ = quiet(Command::new(tool.as_str()).args(remove)).status();
            }
            How::Local { children, .. } => {
                for child in children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

/// Postgres and Redis in containers. On Linux they listen on Unix sockets in
/// a mounted directory and have no network. Docker Desktop on macOS cannot
/// share a Unix socket with the host, so there they publish a loopback port.
fn run_containers(tool: &str, major: u64, dir: tempfile::TempDir) -> Result<Servers, CliError> {
    let name = format!("reproit-seeded-{}", hex::encode(rand_bytes()));
    let linux = cfg!(target_os = "linux");
    let run = |suffix: &str, mount: &str, port: u16, image: String, args: &[&str]| {
        let container = format!("{name}-{suffix}");
        let sockets = dir.path().join(suffix);
        std::fs::create_dir(&sockets).map_err(|e| CliError::io("seeded socket directory", &e))?;
        let mut command = Command::new(tool);
        command.args(["run", "-d", "--rm", "--name", container.as_str()]);
        command.args([
            "-e",
            "POSTGRES_USER=reproit",
            "-e",
            "POSTGRES_HOST_AUTH_METHOD=trust",
        ]);
        if linux {
            open_permissions(&sockets)?;
            // `z` relabels the directory for SELinux hosts, so the container may
            // create its socket there. Other hosts ignore it.
            let volume = format!("{}:{mount}:z", sockets.display());
            command.args(["--network", "none", "-v", volume.as_str()]);
        } else {
            command.args(["-p", &format!("127.0.0.1::{port}")]);
        }
        command.arg(&image).args(args);
        checked(
            &command
                .output()
                .map_err(|e| CliError::Replay(format!("{tool} run: {e}")))?,
            &format!("{tool} run {image}"),
        )?;
        Ok::<_, CliError>((container, sockets))
    };
    let pg_args = [
        "-c",
        "fsync=off",
        "-c",
        "synchronous_commit=off",
        "-c",
        "full_page_writes=off",
    ];
    let (postgres, pg_dir) = run(
        "pg",
        "/var/run/postgresql",
        5432,
        format!("postgres:{major}-alpine"),
        &pg_args,
    )?;
    let redis_args = if linux {
        vec![
            "redis-server",
            "--save",
            "",
            "--appendonly",
            "no",
            "--port",
            "0",
            "--unixsocket",
            "/sock/redis.sock",
            "--unixsocketperm",
            "777",
        ]
    } else {
        vec!["redis-server", "--save", "", "--appendonly", "no"]
    };
    let started = run("redis", "/sock", 6379, "redis:7-alpine".into(), &redis_args);
    let (redis, redis_dir) = match started {
        Ok(started) => started,
        Err(error) => {
            let _ = quiet(Command::new(tool).args(["rm", "-f", postgres.as_str()])).status();
            return Err(error);
        }
    };
    let address = |container: &str, port: u16, socket: PathBuf| {
        if linux {
            return Ok(Address::Unix(socket));
        }
        let output = Command::new(tool)
            .args(["port", container, &format!("{port}/tcp")])
            .output();
        let text = checked(
            &output.map_err(|e| CliError::Replay(e.to_string()))?,
            "port",
        )?;
        let first = text.lines().next().unwrap_or_default().trim().to_owned();
        Ok::<_, CliError>(Address::Tcp(first))
    };
    let how = How::Containers {
        tool: tool.to_owned(),
        postgres: postgres.clone(),
        redis: redis.clone(),
    };
    let postgres_address = address(&postgres, 5432, pg_dir.join(".s.PGSQL.5432"));
    let redis_address = address(&redis, 6379, redis_dir.join("redis.sock"));
    // Built first, so an error below still removes the containers.
    let mut servers = Servers {
        how,
        postgres: Address::Unix(PathBuf::new()),
        redis: Address::Unix(PathBuf::new()),
        _dir: dir,
    };
    servers.postgres = postgres_address?;
    servers.redis = redis_address?;
    Ok(servers)
}

/// Postgres and Redis from the `[seeded]` binaries, on Unix sockets only.
fn local(bin: &Path, redis_server: &Path, dir: tempfile::TempDir) -> Result<Servers, CliError> {
    let data = dir.path().join("data");
    let mut initdb = Command::new(bin.join("initdb"));
    initdb
        .arg("-D")
        .arg(&data)
        .args(["-U", "reproit", "--auth=trust", "-E", "UTF8", "--no-sync"]);
    checked(
        &initdb
            .output()
            .map_err(|e| CliError::Replay(format!("initdb: {e}")))?,
        "initdb",
    )?;
    let log = |name: &str| std::fs::File::create(dir.path().join(name)).map(Stdio::from);
    let log_error = |e: std::io::Error| CliError::io("seeded server log", &e);
    let mut postgres = Command::new(bin.join("postgres"));
    postgres.arg("-D").arg(&data).arg("-k").arg(dir.path());
    postgres.args(["-c", "listen_addresses=", "-c", "fsync=off"]);
    postgres
        .stdout(log("postgres.log").map_err(log_error)?)
        .stderr(log("postgres.err").map_err(log_error)?);
    let postgres = postgres
        .spawn()
        .map_err(|e| CliError::Replay(format!("postgres: {e}")))?;
    let socket = dir.path().join("redis.sock");
    let mut redis = Command::new(redis_server);
    redis
        .args([
            "--save",
            "",
            "--appendonly",
            "no",
            "--port",
            "0",
            "--unixsocket",
        ])
        .arg(&socket);
    let redis = quiet(&mut redis).spawn();
    let mut children = vec![postgres];
    match redis {
        Ok(redis) => children.push(redis),
        Err(error) => {
            for child in &mut children {
                let _ = child.kill();
            }
            return Err(CliError::Replay(format!("redis-server: {error}")));
        }
    }
    let redis_cli = redis_server.with_file_name("redis-cli");
    let how = How::Local {
        bin: bin.to_owned(),
        redis_cli,
        children,
    };
    Ok(Servers {
        how,
        postgres: Address::Unix(dir.path().join(".s.PGSQL.5432")),
        redis: Address::Unix(socket),
        _dir: dir,
    })
}

fn quiet(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// Runs `command` with `input` on stdin and returns its stdout.
fn piped(mut command: Command, input: &str, what: &str) -> Result<String, CliError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CliError::Replay(format!("cannot run {what}: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| CliError::io(what, &e))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| CliError::io(what, &e))?;
    checked(&output, what)
}

fn checked(output: &Output, what: &str) -> Result<String, CliError> {
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(CliError::Replay(format!("{what} failed: {}", error.trim())))
}

fn rand_bytes() -> [u8; 4] {
    let mut bytes = [0_u8; 4];
    let _ = getrandom::fill(&mut bytes);
    bytes
}

/// The container's server runs as another user, so it must create its
/// socket in the mounted directory.
fn open_permissions(path: &Path) -> Result<(), CliError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777))
            .map_err(|e| CliError::io("seeded socket directory", &e))?;
    }
    let _ = path;
    Ok(())
}

/// Copies bytes between the app's Unix socket and a server, so the app
/// needs no network.
#[cfg(unix)]
mod relay {
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, TcpStream};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::Address;

    /// Connections one relay serves at once. A pool rarely opens more than
    /// ten, and each one costs two threads.
    pub const RELAYED: usize = 64;

    pub struct Relay {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Relay {
        pub fn start(at: &Path, to: &Address) -> Result<Relay, String> {
            let listener =
                UnixListener::bind(at).map_err(|e| format!("relay {}: {e}", at.display()))?;
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
            let (stop, to) = (Arc::new(AtomicBool::new(false)), to.clone());
            let active = Arc::new(AtomicUsize::new(0));
            let stopped = Arc::clone(&stop);
            let thread = std::thread::Builder::new()
                .name("reproit-seeded-relay".into())
                .spawn(move || {
                    while !stopped.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((client, _)) if active.load(Ordering::Relaxed) < 2 * RELAYED => {
                                let _ = client.set_nonblocking(false);
                                pipe(client, &to, &active);
                            }
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => return,
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(Relay {
                stop,
                thread: Some(thread),
            })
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

    trait Half: Read + Write + Send + 'static {
        fn end_writes(&self);
    }

    impl Half for UnixStream {
        fn end_writes(&self) {
            let _ = self.shutdown(Shutdown::Write);
        }
    }

    impl Half for TcpStream {
        fn end_writes(&self) {
            let _ = self.shutdown(Shutdown::Write);
        }
    }

    fn pipe(client: UnixStream, to: &Address, active: &Arc<AtomicUsize>) {
        let joined = match to {
            Address::Unix(path) => {
                UnixStream::connect(path).and_then(|server| join(client, server, active))
            }
            Address::Tcp(address) => {
                TcpStream::connect(address).and_then(|server| join(client, server, active))
            }
        };
        // A server that refuses the connection closes the app's side too.
        let _ = joined;
    }

    fn join<S: Half + TryClone>(
        client: UnixStream,
        server: S,
        active: &Arc<AtomicUsize>,
    ) -> io::Result<()> {
        let (client_copy, server_copy) = (client.try_clone()?, server.try_clone_half()?);
        active.fetch_add(2, Ordering::Relaxed);
        copy(client, server_copy, Arc::clone(active));
        copy(server, client_copy, Arc::clone(active));
        Ok(())
    }

    trait TryClone: Sized {
        fn try_clone_half(&self) -> io::Result<Self>;
    }

    impl TryClone for UnixStream {
        fn try_clone_half(&self) -> io::Result<Self> {
            self.try_clone()
        }
    }

    impl TryClone for TcpStream {
        fn try_clone_half(&self) -> io::Result<Self> {
            self.try_clone()
        }
    }

    fn copy<R: Half, W: Half>(mut from: R, mut to: W, active: Arc<AtomicUsize>) {
        let spawned = std::thread::Builder::new()
            .name("reproit-seeded-pipe".into())
            .spawn(move || {
                let _ = io::copy(&mut from, &mut to);
                to.end_writes();
                active.fetch_sub(1, Ordering::Relaxed);
            });
        drop(spawned);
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
        let _pg =
            relay::Relay::start(&dir.path().join("pg/.s.PGSQL.5432"), &servers.postgres).unwrap();
        let _redis = relay::Relay::start(&dir.path().join("redis.sock"), &servers.redis).unwrap();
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

    #[test]
    fn container_servers_seed_and_relay() {
        match Servers::start(&config::Seeded::default(), DEFAULT_MAJOR, true) {
            Ok(servers) => seeds_and_relays(&servers),
            Err(error) if error.to_string().contains("needs Docker") => {
                eprintln!("skipped: no Docker or Podman");
            }
            Err(error) => panic!("{error}"),
        }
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
        seeds_and_relays(&Servers::start(&seeded, DEFAULT_MAJOR, false).unwrap());
    }
}
