//! The stores that seeded replay starts (decision 320): only those that the
//! capture used, of a SQL server (Postgres or MySQL), Redis, and MongoDB.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use reproit_engine::bridge::Store;
use reproit_record::{Call, Capture, Effect, System, config};

use super::reach::{Daemon, Route};
use super::shared::{self, Lease, POOL, SQL_SLOTS};
use super::{
    Address, DEFAULT_MAJOR, Local, PG_SOCKET, POSTGRES_FAST, Servers, argv, mysql, output,
};
use super::{ENV_MYSQL_BIN, ENV_POSTGRES_BIN, ENV_REDIS_SERVER, reach};
use crate::error::CliError;

const REDIS_ARGS: [&str; 4] = ["--save", "", "--appendonly", "no"];
/// The Postgres data folder (`PGDATA`) in memory, at most 2 GiB.
const PG_RUN: [&str; 2] = ["--tmpfs", "/tmp:mode=1777,size=2g"];
/// The full name of an official image. Podman resolves a short name only
/// where its registries list allows it.
pub(super) const LIBRARY: &str = "docker.io/library/";

/// The stores that a capture used. Seeded replay starts, checks, resets,
/// forwards, and seeds only these. `sql` is only Postgres or MySQL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stores {
    pub sql: Option<System>,
    pub redis: bool,
    pub mongodb: bool,
}

impl Stores {
    /// The stores of the calls in `capture`. `sql` is the SQL system that
    /// seeded replay seeds when the capture holds more than one.
    pub fn of(capture: &Capture, sql: System) -> Stores {
        let effects = capture.operations().flat_map(|op| &op.effects);
        let add = |s: Stores, e: &Effect| s.with_store_of(Some(&e.call)).unwrap_or(s);
        let mut stores = effects.fold(Stores::default(), add);
        stores.sql = stores.sql.and(Some(sql));
        stores
    }

    /// These stores and the store of `call`, when `call` is the first call
    /// of a store that is not in these stores. A capture seeds one SQL
    /// system, so a call of the other SQL system adds nothing.
    pub fn with_store_of(self, call: Option<&Call>) -> Option<Stores> {
        let mut more = self;
        match call?.statement()?.0 {
            system @ (System::Postgres | System::Mysql) => drop(more.sql.get_or_insert(system)),
            System::Redis => more.redis = true,
            System::Mongodb => more.mongodb = true,
            _ => {}
        }
        (more != self).then_some(more)
    }
}

/// The product name of a seeded store, as a message names it.
pub fn product(system: System) -> &'static str {
    match system {
        System::Mysql => "MySQL",
        System::Redis => "Redis",
        _ => "Postgres",
    }
}

/// The names of the stores in a message, such as "MongoDB and Redis".
pub fn listed(names: &[&str]) -> String {
    match names {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        _ => names.concat(),
    }
}

/// The seeded SQL server, its client command line, and in a container the `logs` command.
pub(super) struct SqlServer {
    pub system: System,
    pub address: Address,
    pub command: Vec<OsString>,
    pub logs: Option<Vec<OsString>>,
    /// The slot of a shared server (decision 349), or `None` for the run's own.
    pub lease: Option<Lease>,
}

impl SqlServer {
    /// A `DATABASE_URL` for `[seeded] migrate`, which connects at `at`.
    pub fn url(&self, at: &Local, database: &str) -> String {
        match (at, self.system) {
            (at, System::Mysql) => mysql::url(at, database),
            (Local::Unix(socket), _) => {
                let dir = socket.parent().unwrap_or(socket).display();
                format!("postgresql://reproit@localhost/{database}?host={dir}")
            }
            (Local::Tcp(address), _) => format!("postgresql://reproit@{address}/{database}"),
        }
    }

    /// The image's first start runs a temporary server, then the real one, and each logs ready.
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

/// The seeded Redis and its `redis-cli` command line.
pub(super) struct RedisServer {
    pub address: Address,
    pub command: Vec<OsString>,
    pub lease: Option<Lease>,
}

/// The SQL server and Redis of `stores` in containers: leased shared servers
/// when `servers.share` (decision 349), else their own. On the `Mount` route
/// they listen on Unix sockets in a mounted directory, with no network.
/// Otherwise they listen on their port, which the CLI reaches as `daemon` says.
pub(super) fn run_containers(
    servers: &mut Servers,
    daemon: &Daemon,
    stores: Stores,
    major: Option<u64>,
) -> Result<(), CliError> {
    let launch = Launch::new(daemon, servers)?;
    let tool = daemon.tool;
    let exec = |container: &str, program: &str| {
        let mut line = shared::exec(tool, container);
        line.push(program.to_owned());
        argv(&line)
    };
    if let Some(system) = stores.sql {
        let major = major.unwrap_or(DEFAULT_MAJOR);
        let postgres = format!("{LIBRARY}postgres:{major}-alpine {POSTGRES_FAST}");
        let (image, socket, store, options) = match system {
            System::Mysql => (
                mysql::image(launch.mounted),
                mysql::SOCKET,
                Store::Mysql,
                &mysql::RUN[..],
            ),
            // The data folder is in memory: no seeded row reaches the disk.
            _ => (postgres, PG_SOCKET, Store::Postgres, &PG_RUN[..]),
        };
        let image: Vec<&str> = image.split(' ').collect();
        let one = (system.to_string(), socket, store, options);
        let (container, address, lease) = launch.start(servers, one, &image, (1, SQL_SLOTS))?;
        let command = match system {
            System::Mysql => mysql::client(&argv(&shared::exec(tool, &container)), launch.mounted),
            _ => exec(&container, "psql"),
        };
        let ready = matches!(&lease, Some(l) if l.sockets().join(shared::READY).exists());
        let logs = (!ready).then(|| argv(&[tool, "logs", container.as_str()]));
        servers.sql = Some(SqlServer {
            system,
            address,
            command,
            logs,
            lease,
        });
    }
    if stores.redis {
        let redis = format!("{LIBRARY}redis:7-alpine");
        let mut image = vec![redis.as_str(), "redis-server"];
        image.extend(REDIS_ARGS);
        let unix = "--port 0 --unixsocket /sock/redis.sock --unixsocketperm 777";
        image.extend(unix.split(' ').filter(|_| launch.mounted));
        let one = (
            "redis".to_owned(),
            "/sock/redis.sock",
            Store::Redis,
            &[][..],
        );
        let (container, address, lease) = launch.start(servers, one, &image, (POOL, 1))?;
        let mut command = exec(&container, "redis-cli");
        if launch.mounted {
            command.extend(argv(&["-s", "/sock/redis.sock"]));
        }
        servers.redis = Some(RedisServer {
            address,
            command,
            lease,
        });
    }
    Ok(())
}

/// One container: its name suffix, its socket path inside the container,
/// its store, and its own `run` options.
type One<'a> = (String, &'a str, Store, &'a [&'a str]);

/// How this run starts its containers on `daemon`.
pub(super) struct Launch<'a> {
    daemon: &'a Daemon,
    pub mounted: bool,
    /// On the `Mount` route the servers run as the CLI's user, so the CLI can
    /// remove the files that they make in its socket folders (decision 295).
    user: String,
    own: String,
}

impl<'a> Launch<'a> {
    // Only Unix reads the owner of the folder, which can fail.
    #[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
    pub fn new(daemon: &'a Daemon, servers: &Servers) -> Result<Launch<'a>, CliError> {
        let mounted = daemon.route == Route::Mount;
        #[cfg(unix)]
        let user = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(servers.dir.path());
            let meta = meta.map_err(|e| CliError::io("seeded folder", &e))?;
            format!("{}:{}", meta.uid(), meta.gid())
        };
        #[cfg(not(unix))]
        let user = {
            let _ = servers;
            String::new()
        };
        let own = format!("reproit-seeded-{}", crate::app::random_token());
        let user = if mounted { user } else { String::new() };
        Ok(Launch {
            daemon,
            mounted,
            user,
            own,
        })
    }

    /// Leases a shared server of `one` from `pool` (servers, runs on each), or
    /// starts the run's own. Gives the container, the CLI's address, and the lease.
    pub fn start(
        &self,
        servers: &mut Servers,
        (suffix, socket, store, options): One,
        image: &[&str],
        pool: (usize, usize),
    ) -> Result<(String, Address, Option<Lease>), CliError> {
        let (mount, file) = socket.rsplit_once('/').unwrap_or_default();
        let (route, user) = (self.daemon.route, &self.user);
        let kind = format!("{route:?} {user} {options:?} {image:?}");
        let launch = |name: &str, sockets: &Path, labels: Vec<String>, image: &[String]| {
            self.launch(name, (sockets, mount), labels, (store, options), image)
        };
        let share = (servers.share, kind.as_str(), pool);
        let own = (
            format!("{}-{suffix}", self.own),
            servers.dir.path(),
            suffix.as_str(),
        );
        let (name, sockets, lease) = shared::place(self.daemon, share, own, image, &launch)?;
        if lease.is_none() {
            // Added first, so an error below still removes the container.
            // `-v`: the images declare volumes, and a removed container leaves them.
            let mut stop = Command::new(self.daemon.tool);
            stop.args(["rm", "-f", "-v", name.as_str()]);
            servers.stop_commands.push(stop);
            launch(&name, &sockets, reach::labels(), &shared::strings(image))?;
        }
        let address = if self.mounted {
            Address::Unix(sockets.join(file))
        } else {
            self.daemon.address(&name, store)?
        };
        Ok((name, address, lease))
    }

    fn launch(
        &self,
        name: &str,
        (sockets, mount): (&Path, &str),
        labels: Vec<String>,
        (store, options): (Store, &[&str]),
        image: &[String],
    ) -> Result<(), CliError> {
        let io = |e: std::io::Error| CliError::io("seeded socket directory", &e);
        std::fs::create_dir_all(sockets).map_err(io)?;
        let tool = self.daemon.tool;
        let mut command = Command::new(tool);
        command
            .args(["run", "-d", "--rm", "--name", name])
            .args(labels);
        command.args("-e POSTGRES_USER=reproit -e POSTGRES_HOST_AUTH_METHOD=trust".split(' '));
        // The image's own data folder belongs to `postgres`, so `initdb` as the
        // CLI's user makes a new one.
        command.args("-e PGDATA=/tmp/pgdata -e MYSQL_ALLOW_EMPTY_PASSWORD=yes".split(' '));
        if self.mounted {
            command.args(["--user", self.user.as_str()]);
        }
        self.daemon.reachable(&mut command, store, sockets, mount);
        command.args(options);
        output(command.args(image), "", &format!("{tool} run {}", image[0])).map(drop)
    }
}

/// The SQL server and Redis of `stores` from the `[seeded]` binaries, on
/// Unix sockets only. Only the binaries of the stores used must be set.
pub(super) fn local(
    servers: &mut Servers,
    seeded: &config::Seeded,
    stores: Stores,
    silent: &str,
) -> Result<(), CliError> {
    let sql = stores.sql.map(|system| match system {
        System::Mysql => (&seeded.mysql, ENV_MYSQL_BIN, system),
        _ => (&seeded.postgres, ENV_POSTGRES_BIN, system),
    });
    let redis = (&seeded.redis, ENV_REDIS_SERVER, System::Redis);
    let redis = stores.redis.then_some(redis);
    let all = sql.into_iter().chain(redis);
    let missing: Vec<_> = all.filter(|(bin, ..)| bin.is_none()).collect();
    if !missing.is_empty() {
        let names: Vec<_> = missing.iter().map(|m| product(m.2)).collect();
        let variables: Vec<_> = missing.iter().map(|m| m.1).collect();
        let keys: Vec<_> = missing.iter().map(|m| m.2.as_str()).collect();
        let (names, variables, keys) = (listed(&names), listed(&variables), listed(&keys));
        return Err(CliError::Replay(format!(
            "seeded replay needs Docker or Podman, or local {names} binaries: set \
             {variables} on this machine, or [seeded] {keys} in reproit.toml{silent}"
        )));
    }
    let dir = servers.dir.path().to_owned();
    let spawn = |mut process: Command, name: &str| {
        let child = process.spawn();
        child.map_err(|e| CliError::Replay(format!("{name}: {e}")))
    };
    if let Some((Some(bin), _, system)) = sql {
        let ((process, server), stop) = match system {
            System::Mysql => mysql::local_commands(bin, &dir)?,
            _ => local_postgres(bin, &dir)?,
        };
        // The stop command comes first, so an error below still stops the server.
        servers.stop_commands.push(stop);
        servers.processes.push(spawn(process, product(system))?);
        servers.sql = Some(server);
    }
    if let Some((Some(server), ..)) = redis {
        let socket = dir.join("redis.sock");
        let mut process = Command::new(server);
        process.args(REDIS_ARGS);
        process.args(["--port", "0", "--unixsocket"]).arg(&socket);
        process.stdout(log_file(&dir, "redis.log")?);
        process.stderr(log_file(&dir, "redis.err")?);
        servers.processes.push(spawn(process, "redis-server")?);
        let cli = server.with_file_name("redis-cli");
        let command = argv(&[cli.as_os_str(), "-s".as_ref(), socket.as_os_str()]);
        let address = Address::Unix(socket);
        servers.redis = Some(RedisServer {
            address,
            command,
            lease: None,
        });
    }
    Ok(())
}

/// A local SQL server: its command and the server, then its stop command.
pub(super) type LocalSql = ((Command, SqlServer), Command);

/// Postgres from the `[seeded] postgres` binaries in `dir`.
fn local_postgres(bin: &Path, dir: &Path) -> Result<LocalSql, CliError> {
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
    postgres.stdout(log_file(dir, "postgres.log")?);
    postgres.stderr(log_file(dir, "postgres.err")?);
    // `pg_ctl stop`: a killed Postgres keeps its shared memory, and macOS
    // allows only 32 segments.
    let mut stop = Command::new(bin.join("pg_ctl"));
    stop.args(["stop", "-m", "fast", "-w", "-D"]).arg(&data);
    let psql = bin.join("psql");
    let command = argv(&[psql.as_os_str(), "-h".as_ref(), dir.as_os_str()]);
    let address = Address::Unix(dir.join(".s.PGSQL.5432"));
    let server = SqlServer {
        system: System::Postgres,
        address,
        command,
        logs: None,
        lease: None,
    };
    Ok(((postgres, server), stop))
}

pub(super) fn log_file(dir: &Path, name: &str) -> Result<Stdio, CliError> {
    let file = std::fs::File::create(dir.join(name)).map(Stdio::from);
    file.map_err(|e| CliError::io("seeded server log", &e))
}

#[cfg(test)]
mod tests {
    use reproit_record::{Capture, System};
    use serde_json::{Value, json};

    use super::{Stores, listed};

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
            sql: Some(System::Postgres),
            ..Stores::default()
        };
        assert_eq!(stores, expected);
    }

    #[test]
    fn each_single_store_capture_has_only_that_store() {
        let mysql = Stores::of(&capture_with(&[System::Mysql]), System::Mysql);
        assert_eq!(
            (mysql.sql, mysql.redis, mysql.mongodb),
            (Some(System::Mysql), false, false)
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
        assert_eq!(postgres.and_then(|s| s.sql), Some(System::Postgres));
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
            sql: Some(System::Postgres),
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
