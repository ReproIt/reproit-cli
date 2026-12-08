//! The stores that seeded replay starts (decision 320): only the stores that
//! the capture used. A store is a SQL server (Postgres or MySQL), Redis, or
//! MongoDB. A capture with no store call starts none.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use reproit_record::{Call, Capture, System, config};

use super::{
    Address, DEFAULT_MAJOR, ENV_MYSQL_BIN, ENV_POSTGRES_BIN, ENV_REDIS_SERVER, PG_SOCKET,
    POSTGRES_FAST, Servers, argv, mysql, output, reach,
};
use crate::app;
use crate::error::CliError;

const REDIS_ARGS: [&str; 4] = ["--save", "", "--appendonly", "no"];

/// The SQL system of a seeded SQL store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlStore {
    Postgres,
    Mysql,
}

impl SqlStore {
    pub fn system(self) -> System {
        match self {
            SqlStore::Postgres => System::Postgres,
            SqlStore::Mysql => System::Mysql,
        }
    }
}

/// The stores that a capture used. Each field is one store, and seeded
/// replay starts, checks, resets, relays, and seeds only these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stores {
    /// The one SQL system that seeded replay seeds, if the capture used SQL.
    pub sql: Option<SqlStore>,
    pub redis: bool,
    pub mongodb: bool,
}

impl Stores {
    /// The stores of the calls in `capture`. `sql` is the SQL system that
    /// seeded replay seeds when the capture holds more than one.
    pub fn of(capture: &Capture, sql: System) -> Stores {
        let effects = capture.operations().flat_map(|op| &op.effects);
        let systems: Vec<System> = effects
            .filter_map(|e| e.call.statement())
            .map(|s| s.0)
            .collect();
        let used = |system: System| systems.contains(&system);
        let sql_store = match sql {
            System::Mysql => SqlStore::Mysql,
            _ => SqlStore::Postgres,
        };
        let any_sql = used(System::Postgres) || used(System::Mysql);
        Stores {
            sql: any_sql.then_some(sql_store),
            redis: used(System::Redis),
            mongodb: used(System::Mongodb),
        }
    }

    /// These stores and the store of `call`, when `call` is the first call
    /// of a store that is not in these stores. A capture seeds one SQL
    /// system, so a call of the other SQL system adds nothing.
    pub fn with_store_of(self, call: Option<&Call>) -> Option<Stores> {
        let more = match call?.statement()?.0 {
            System::Postgres if self.sql.is_none() => Stores {
                sql: Some(SqlStore::Postgres),
                ..self
            },
            System::Mysql if self.sql.is_none() => Stores {
                sql: Some(SqlStore::Mysql),
                ..self
            },
            System::Redis => Stores {
                redis: true,
                ..self
            },
            System::Mongodb => Stores {
                mongodb: true,
                ..self
            },
            _ => self,
        };
        (more != self).then_some(more)
    }

    /// True when the SQL store or Redis runs, which share one start.
    pub fn has_sql_or_redis(self) -> bool {
        self.sql.is_some() || self.redis
    }
}

/// The product name of a seeded SQL system, as a message names it.
pub fn product(system: System) -> &'static str {
    match system {
        System::Mysql => "MySQL",
        _ => "Postgres",
    }
}

/// The names of the stores in a message, such as "MongoDB and Redis".
pub fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The seeded SQL server.
pub(super) struct SqlServer {
    pub system: System,
    pub address: Address,
    /// The SQL client command line that reaches the server.
    pub command: Vec<OsString>,
    /// Containers: the `logs` command of the SQL container.
    pub logs: Option<Vec<OsString>>,
}

impl SqlServer {
    /// A `DATABASE_URL` for `[seeded] migrate`.
    pub fn url(&self, database: &str) -> String {
        match (&self.address, self.system) {
            (address, System::Mysql) => mysql::url(address, database),
            (Address::Unix(socket), _) => {
                let dir = socket.parent().unwrap_or(socket).display();
                format!("postgresql://reproit@localhost/{database}?host={dir}")
            }
            (Address::Tcp(address), _) => format!("postgresql://reproit@{address}/{database}"),
        }
    }

    /// The image's first start runs a temporary server, then the real one:
    /// each logs that it is ready.
    pub fn initialized(&self) -> bool {
        let Some(logs) = &self.logs else {
            return true;
        };
        let (done, ready) = match self.system {
            System::Mysql => ("init process done", "ready for connections"),
            _ => ("init process complete", "ready to accept connections"),
        };
        let Ok(logs) = Command::new(&logs[0]).args(&logs[1..]).output() else {
            return false;
        };
        let text = String::from_utf8_lossy(&logs.stderr) + String::from_utf8_lossy(&logs.stdout);
        text.contains(done) && text.matches(ready).count() >= 2
    }
}

/// The seeded Redis.
pub(super) struct RedisServer {
    pub address: Address,
    /// The `redis-cli` command line that reaches the server.
    pub command: Vec<OsString>,
}

/// The SQL server and Redis of `stores` in containers. On Linux they listen
/// on Unix sockets in a mounted directory and have no network. Docker
/// Desktop on macOS cannot share a Unix socket with the host, so there they
/// publish a loopback port.
pub(super) fn run_containers(
    servers: &mut Servers,
    tool: &str,
    stores: Stores,
    major: Option<u64>,
) -> Result<(), CliError> {
    let name = format!("reproit-seeded-{}", app::random_token());
    let sql = stores.sql.map(SqlStore::system);
    let mut names = Vec::new();
    names.extend(sql.map(|system| format!("{name}-{system}")));
    names.extend(stores.redis.then(|| format!("{name}-redis")));
    let mut stop = Command::new(tool);
    // `-v`: the images declare volumes, and a removed container leaves them.
    stop.args(["rm", "-f", "-v"]).args(&names);
    // Added first, so an error below still removes the containers.
    servers.stop_commands.push(stop);
    let linux = cfg!(target_os = "linux");
    let container = Container::new(tool, servers.dir(), linux)?;
    let exec = |container: &str, program: &str| argv(&[tool, "exec", "-i", container, program]);
    if let Some(system) = sql {
        let suffix = system.to_string();
        let full = format!("{name}-{suffix}");
        let major = major.unwrap_or(DEFAULT_MAJOR);
        let postgres = format!("postgres:{major}-alpine {POSTGRES_FAST}");
        let (image, socket, port, command) = match system {
            System::Mysql => {
                let client = mysql::client(tool, &full, linux);
                (mysql::image(linux), mysql::SOCKET, 3306, client)
            }
            _ => (postgres, PG_SOCKET, 5432, exec(&full, "psql")),
        };
        let image: Vec<&str> = image.split(' ').collect();
        let address = container.start(&full, &suffix, (socket, port), &image)?;
        let logs = Some(argv(&[tool, "logs", full.as_str()]));
        servers.sql = Some(SqlServer {
            system,
            address,
            command,
            logs,
        });
    }
    if stores.redis {
        let full = format!("{name}-redis");
        let mut command = exec(&full, "redis-cli");
        let mut image = vec!["redis:7-alpine", "redis-server"];
        image.extend(REDIS_ARGS);
        if linux {
            command.extend(argv(&["-s", "/sock/redis.sock"]));
            image.extend("--port 0 --unixsocket /sock/redis.sock --unixsocketperm 777".split(' '));
        }
        let address = container.start(&full, "redis", ("/sock/redis.sock", 6379), &image)?;
        servers.redis = Some(RedisServer { address, command });
    }
    Ok(())
}

/// What every seeded container shares.
struct Container<'a> {
    tool: &'a str,
    root: PathBuf,
    linux: bool,
    labels: Vec<String>,
    /// On Linux the servers run as the CLI's user, so the CLI can remove the
    /// files that they make in its socket folders (decision 295).
    #[cfg(unix)]
    user: String,
}

impl Container<'_> {
    fn new<'t>(tool: &'t str, root: &Path, linux: bool) -> Result<Container<'t>, CliError> {
        #[cfg(unix)]
        let user = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(root).map_err(|e| CliError::io("seeded folder", &e))?;
            format!("{}:{}", meta.uid(), meta.gid())
        };
        Ok(Container {
            tool,
            root: root.to_owned(),
            linux,
            labels: reach::labels(),
            #[cfg(unix)]
            user,
        })
    }

    /// Starts one container: its name, its socket folder, its socket path
    /// inside the container and its port, then the image and its arguments.
    fn start(
        &self,
        container: &str,
        folder: &str,
        (socket, port): (&str, u16),
        image: &[&str],
    ) -> Result<Address, CliError> {
        let (tool, sockets) = (self.tool, self.root.join(folder));
        std::fs::create_dir(&sockets).map_err(|e| CliError::io("seeded socket directory", &e))?;
        let mut command = Command::new(tool);
        command.args(["run", "-d", "--rm", "--name", container]);
        command.args(&self.labels);
        command.args("-e POSTGRES_USER=reproit -e POSTGRES_HOST_AUTH_METHOD=trust".split(' '));
        // The image's own data folder belongs to `postgres`, so `initdb` as the
        // CLI's user makes a new one.
        command.args(["-e", "PGDATA=/tmp/pgdata"]);
        command.args(["-e", "MYSQL_ALLOW_EMPTY_PASSWORD=yes"]);
        let (mount, file) = socket.rsplit_once('/').unwrap_or_default();
        if self.linux {
            #[cfg(unix)]
            command.args(["--user", self.user.as_str()]);
            // `z` relabels the directory for SELinux hosts, so the container may
            // create its socket there. Other hosts ignore it.
            let volume = format!("{}:{mount}:z", sockets.display());
            command.args(["--network", "none", "-v", volume.as_str()]);
        } else {
            command.args(["-p", &format!("127.0.0.1::{port}")]);
        }
        output(command.args(image), "", &format!("{tool} run {}", image[0]))?;
        if self.linux {
            return Ok(Address::Unix(sockets.join(file)));
        }
        let (mut query, port) = (Command::new(tool), format!("{port}/tcp"));
        let text = output(query.args(["port", container, &port]), "", "port")?;
        let address = text.lines().next().unwrap_or_default().trim().to_owned();
        Ok(Address::Tcp(address))
    }
}

/// The SQL server and Redis of `stores` from the `[seeded]` binaries, on
/// Unix sockets only. Only the binaries of the stores used must be set.
pub(super) fn local(
    servers: &mut Servers,
    seeded: &config::Seeded,
    stores: Stores,
) -> Result<(), CliError> {
    let sql = match stores.sql {
        Some(SqlStore::Mysql) => Some((&seeded.mysql, ENV_MYSQL_BIN, SqlStore::Mysql)),
        Some(SqlStore::Postgres) => Some((&seeded.postgres, ENV_POSTGRES_BIN, SqlStore::Postgres)),
        None => None,
    };
    let redis = stores.redis.then_some((&seeded.redis, ENV_REDIS_SERVER));
    let mut missing: Vec<(&str, &str, String)> = Vec::new();
    if let Some((None, variable, store)) = sql {
        let system = store.system();
        missing.push((product(system), variable, system.to_string()));
    }
    if let Some((None, variable)) = redis {
        missing.push(("Redis", variable, "redis".into()));
    }
    if !missing.is_empty() {
        let names: Vec<&str> = missing.iter().map(|m| m.0).collect();
        let variables: Vec<&str> = missing.iter().map(|m| m.1).collect();
        let keys: Vec<&str> = missing.iter().map(|m| m.2.as_str()).collect();
        let (names, variables, keys) = (listed(&names), listed(&variables), listed(&keys));
        let reason = format!(
            "seeded replay needs Docker or Podman, or local {names} binaries: set \
             {variables} on this machine, or [seeded] {keys} in reproit.toml"
        );
        return Err(CliError::Replay(reason));
    }
    let dir = servers.dir().to_owned();
    if let Some((Some(bin), _, store)) = sql {
        let (sql, stop) = match store {
            SqlStore::Mysql => mysql::local_commands(bin, &dir)?,
            SqlStore::Postgres => local_postgres_commands(bin, &dir)?,
        };
        // The stop command comes first, so an error below still stops the server.
        servers.stop_commands.push(stop);
        let (mut process, server) = sql;
        let process = process.spawn();
        let name = product(server.system);
        servers
            .processes
            .push(process.map_err(|e| CliError::Replay(format!("{name}: {e}")))?);
        servers.sql = Some(server);
    }
    if let Some((Some(server), _)) = redis {
        let (mut process, address, command) = local_redis(server, &dir)?;
        let process = process.spawn();
        servers
            .processes
            .push(process.map_err(|e| CliError::Replay(format!("redis-server: {e}")))?);
        servers.redis = Some(RedisServer { address, command });
    }
    Ok(())
}

/// A local SQL server: its command and the server, then its stop command.
pub(super) type LocalSql = ((Command, SqlServer), Command);

/// Postgres from the `[seeded] postgres` binaries in `dir`.
fn local_postgres_commands(bin: &Path, dir: &Path) -> Result<LocalSql, CliError> {
    let data = dir.join("data");
    // Without `pg_ctl` Postgres could only be killed, which leaks its memory.
    let programs = ["initdb", "postgres", "pg_ctl", "psql"];
    if let Some(program) = programs.into_iter().find(|p| !bin.join(p).is_file()) {
        let reason = format!("[seeded] postgres has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
    let mut initdb = Command::new(bin.join("initdb"));
    initdb.arg("-D").arg(&data);
    initdb.args(["-U", "reproit", "--auth=trust", "-E", "UTF8", "--no-sync"]);
    output(&mut initdb, "", "initdb")?;
    let mut postgres = Command::new(bin.join("postgres"));
    postgres.arg("-D").arg(&data).arg("-k").arg(dir);
    postgres.args(["-c", "listen_addresses="]);
    postgres.args(POSTGRES_FAST.split(' '));
    let (out, err) = (
        log_file(dir, "postgres.log")?,
        log_file(dir, "postgres.err")?,
    );
    postgres.stdout(out).stderr(err);
    // `pg_ctl stop`: a killed Postgres keeps its shared memory, and macOS
    // allows only 32 segments.
    let mut stop = Command::new(bin.join("pg_ctl"));
    stop.args(["stop", "-m", "fast", "-w", "-D"]).arg(&data);
    let psql = bin.join("psql");
    let server = SqlServer {
        system: System::Postgres,
        address: Address::Unix(dir.join(".s.PGSQL.5432")),
        command: argv(&[psql.as_os_str(), "-h".as_ref(), dir.as_os_str()]),
        logs: None,
    };
    Ok(((postgres, server), stop))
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

pub(super) fn log_file(dir: &Path, name: &str) -> Result<Stdio, CliError> {
    let file = std::fs::File::create(dir.join(name)).map(Stdio::from);
    file.map_err(|e| CliError::io("seeded server log", &e))
}

#[cfg(test)]
mod tests {
    use reproit_record::{Capture, System};
    use serde_json::{Value, json};

    use super::{SqlStore, Stores, listed};

    /// A capture whose target made one call of each of `systems`.
    fn capture_with(systems: &[System]) -> Capture {
        let effect = |(seq, system): (usize, &System)| match system {
            System::Redis => json!({"seq": seq, "kind": "cache", "call_key": "k",
                "end": "result", "call": {"command": "GET", "args": ["k"]}, "result": {"ok": null}}),
            _ => json!({"seq": seq, "kind": "database", "call_key": "k", "end": "result",
                "call": {"system": system, "sql": "SELECT 1", "params": []},
                "result": {"ok": {"rows": []}}}),
        };
        let effects: Vec<Value> = systems.iter().enumerate().map(effect).collect();
        let outcome = json!({"status": 200, "headers": [], "body": {"encoding": "empty"},
            "body_digest": "sha256:0", "error": null});
        let operation = |id: &str, kind: &str, effects: Value| {
            json!({"id": id, "name": id, "parent": null, "kind": kind, "input": {},
                "effects": effects, "outcome": outcome})
        };
        serde_json::from_value(json!({"format": 2, "id": "f-1", "label": "failure",
            "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
            "captured_at_ms": 0, "replayability": {"state": "complete"},
            "startup": operation("startup", "startup", json!([])), "prefix": [],
            "target": operation("h1", "task", json!(effects)), "expected": outcome,
            "children": [], "ported": null}))
        .unwrap()
    }

    #[test]
    fn a_mongodb_and_redis_capture_has_no_sql_store() {
        let capture = capture_with(&[System::Mongodb, System::Redis]);
        let stores = Stores::of(&capture, System::Postgres);
        let expected = Stores {
            sql: None,
            redis: true,
            mongodb: true,
        };
        assert_eq!(stores, expected);
    }

    #[test]
    fn a_postgres_only_capture_has_no_redis() {
        let stores = Stores::of(&capture_with(&[System::Postgres]), System::Postgres);
        let expected = Stores {
            sql: Some(SqlStore::Postgres),
            ..Stores::default()
        };
        assert_eq!(stores, expected);
    }

    #[test]
    fn each_single_store_capture_has_only_that_store() {
        let mysql = Stores::of(&capture_with(&[System::Mysql]), System::Mysql);
        assert_eq!(
            (mysql.sql, mysql.redis, mysql.mongodb),
            (Some(SqlStore::Mysql), false, false)
        );
        let redis = Stores::of(&capture_with(&[System::Redis]), System::Postgres);
        assert_eq!((redis.sql, redis.redis, redis.mongodb), (None, true, false));
        let mongodb = Stores::of(&capture_with(&[System::Mongodb]), System::Postgres);
        assert_eq!(
            (mongodb.sql, mongodb.redis, mongodb.mongodb),
            (None, false, true)
        );
        assert_eq!(
            Stores::of(&capture_with(&[]), System::Postgres),
            Stores::default()
        );
    }

    #[test]
    fn the_first_call_of_a_new_store_adds_that_store_only() {
        let call = |system| capture_with(&[system]).target.effects[0].call.clone();
        let none = Stores::default();
        let postgres = none.with_store_of(Some(&call(System::Postgres)));
        assert_eq!(postgres.and_then(|s| s.sql), Some(SqlStore::Postgres));
        let redis = none.with_store_of(Some(&call(System::Redis))).unwrap();
        assert_eq!(
            redis,
            Stores {
                redis: true,
                ..none
            }
        );
        let mongodb = redis.with_store_of(Some(&call(System::Mongodb))).unwrap();
        assert_eq!(
            mongodb,
            Stores {
                redis: true,
                mongodb: true,
                sql: None
            }
        );
        // A store that runs, the other SQL system, and no call add nothing.
        assert_eq!(redis.with_store_of(Some(&call(System::Redis))), None);
        let pg = Stores {
            sql: Some(SqlStore::Postgres),
            ..none
        };
        assert_eq!(pg.with_store_of(Some(&call(System::Mysql))), None);
        assert_eq!(pg.with_store_of(None), None);
    }

    #[test]
    fn a_message_lists_the_store_names() {
        assert_eq!(listed(&["MongoDB"]), "MongoDB");
        assert_eq!(listed(&["Postgres", "Redis"]), "Postgres and Redis");
    }
}
