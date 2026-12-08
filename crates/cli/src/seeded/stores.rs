//! The stores that seeded replay starts (decision 320): only those that the
//! capture used, of a SQL server (Postgres or MySQL), Redis, and MongoDB.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use reproit_record::{Call, Capture, System, config};

use super::{Address, DEFAULT_MAJOR, PG_SOCKET, POSTGRES_FAST, Servers, argv, mysql, output};
use super::{ENV_MYSQL_BIN, ENV_POSTGRES_BIN, ENV_REDIS_SERVER, reach};
use crate::error::CliError;

const REDIS_ARGS: [&str; 4] = ["--save", "", "--appendonly", "no"];

/// The stores that a capture used. Seeded replay starts, checks, resets,
/// relays, and seeds only these. `sql` is only Postgres or MySQL.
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
        let add =
            |s: Stores, e: &reproit_record::Effect| s.with_store_of(Some(&e.call)).unwrap_or(s);
        let stores = effects.fold(Stores::default(), add);
        Stores {
            sql: stores.sql.map(|_| sql),
            ..stores
        }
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

/// The product name of a seeded SQL system, as a message names it.
pub fn product(system: System) -> &'static str {
    if system == System::Mysql {
        "MySQL"
    } else {
        "Postgres"
    }
}

/// The names of the stores in a message, such as "MongoDB and Redis".
pub fn listed(names: &[&str]) -> String {
    match names {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        _ => names.concat(),
    }
}

/// The seeded SQL server, its client command line, and in a container the
/// `logs` command.
pub(super) struct SqlServer {
    pub system: System,
    pub address: Address,
    pub command: Vec<OsString>,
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

/// The seeded Redis and its `redis-cli` command line.
pub(super) struct RedisServer {
    pub address: Address,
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
    let name = format!("reproit-seeded-{}", crate::app::random_token());
    let names: Vec<_> = (stores.sql.map(|s| s.to_string()).into_iter())
        .chain(stores.redis.then(|| "redis".to_owned()))
        .map(|suffix| format!("{name}-{suffix}"))
        .collect();
    let mut stop = Command::new(tool);
    // `-v`: the images declare volumes, and a removed container leaves them.
    // Added first, so an error below still removes the containers.
    stop.args(["rm", "-f", "-v"]).args(&names);
    servers.stop_commands.push(stop);
    let (linux, root) = (cfg!(target_os = "linux"), servers.dir().to_owned());
    // On Linux the servers run as the CLI's user, so the CLI can remove the
    // files that they make in its socket folders (decision 295).
    #[cfg(unix)]
    let user = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(&root).map_err(|e| CliError::io("seeded folder", &e))?;
        format!("{}:{}", meta.uid(), meta.gid())
    };
    let labels = reach::labels();
    // One container: its name suffix, its socket path inside the container,
    // its port, then the image and its arguments.
    let start = |suffix: &str, socket: &str, port: u16, image: &[&str]| -> Result<_, CliError> {
        let (container, sockets) = (format!("{name}-{suffix}"), root.join(suffix));
        std::fs::create_dir(&sockets).map_err(|e| CliError::io("seeded socket directory", &e))?;
        let mut command = Command::new(tool);
        command.args(["run", "-d", "--rm", "--name", container.as_str()]);
        command.args(&labels);
        command.args("-e POSTGRES_USER=reproit -e POSTGRES_HOST_AUTH_METHOD=trust".split(' '));
        // The image's own data folder belongs to `postgres`, so `initdb` as the
        // CLI's user makes a new one.
        command.args([
            "-e",
            "PGDATA=/tmp/pgdata",
            "-e",
            "MYSQL_ALLOW_EMPTY_PASSWORD=yes",
        ]);
        let (mount, file) = socket.rsplit_once('/').unwrap_or_default();
        if linux {
            #[cfg(unix)]
            command.args(["--user", user.as_str()]);
            // `z` relabels the directory for SELinux hosts, so the container may
            // create its socket there. Other hosts ignore it.
            let volume = format!("{}:{mount}:z", sockets.display());
            command.args(["--network", "none", "-v", volume.as_str()]);
        } else {
            command.args(["-p", &format!("127.0.0.1::{port}")]);
        }
        output(command.args(image), "", &format!("{tool} run {}", image[0]))?;
        if linux {
            return Ok((container, Address::Unix(sockets.join(file))));
        }
        let (mut query, port) = (Command::new(tool), format!("{port}/tcp"));
        let text = output(query.args(["port", &container, &port]), "", "port")?;
        Ok((
            container,
            Address::Tcp(text.lines().next().unwrap_or_default().trim().to_owned()),
        ))
    };
    let exec = |container: &str, program: &str| argv(&[tool, "exec", "-i", container, program]);
    if let Some(system) = stores.sql {
        let major = major.unwrap_or(DEFAULT_MAJOR);
        let (image, socket, port) = match system {
            System::Mysql => (mysql::image(linux), mysql::SOCKET, 3306),
            _ => (
                format!("postgres:{major}-alpine {POSTGRES_FAST}"),
                PG_SOCKET,
                5432,
            ),
        };
        let image: Vec<&str> = image.split(' ').collect();
        let (container, address) = start(&system.to_string(), socket, port, &image)?;
        let command = match system {
            System::Mysql => mysql::client(tool, &container, linux),
            _ => exec(&container, "psql"),
        };
        let logs = Some(argv(&[tool, "logs", container.as_str()]));
        servers.sql = Some(SqlServer {
            system,
            address,
            command,
            logs,
        });
    }
    if stores.redis {
        let mut image = vec!["redis:7-alpine", "redis-server"];
        image.extend(REDIS_ARGS);
        let unix = "--port 0 --unixsocket /sock/redis.sock --unixsocketperm 777";
        image.extend(unix.split(' ').filter(|_| linux));
        let (container, address) = start("redis", "/sock/redis.sock", 6379, &image)?;
        let mut command = exec(&container, "redis-cli");
        command.extend(
            argv(&["-s", "/sock/redis.sock"])
                .into_iter()
                .filter(|_| linux),
        );
        servers.redis = Some(RedisServer { address, command });
    }
    Ok(())
}

/// The SQL server and Redis of `stores` from the `[seeded]` binaries, on
/// Unix sockets only. Only the binaries of the stores used must be set.
pub(super) fn local(
    servers: &mut Servers,
    seeded: &config::Seeded,
    stores: Stores,
) -> Result<(), CliError> {
    let sql = stores.sql.map(|system| match system {
        System::Mysql => (&seeded.mysql, ENV_MYSQL_BIN, system),
        _ => (&seeded.postgres, ENV_POSTGRES_BIN, system),
    });
    let redis = stores
        .redis
        .then_some((&seeded.redis, ENV_REDIS_SERVER, System::Redis));
    let missing: Vec<_> = sql
        .into_iter()
        .chain(redis)
        .filter(|(bin, ..)| bin.is_none())
        .collect();
    if !missing.is_empty() {
        let name = |s: System| {
            if s == System::Redis {
                "Redis"
            } else {
                product(s)
            }
        };
        let names: Vec<_> = missing.iter().map(|m| name(m.2)).collect();
        let variables: Vec<_> = missing.iter().map(|m| m.1).collect();
        let keys: Vec<_> = missing.iter().map(|m| m.2.to_string()).collect();
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        let (names, variables, keys) = (listed(&names), listed(&variables), listed(&keys));
        return Err(CliError::Replay(format!(
            "seeded replay needs Docker or Podman, or local {names} binaries: set \
             {variables} on this machine, or [seeded] {keys} in reproit.toml"
        )));
    }
    let dir = servers.dir().to_owned();
    let spawn = |mut process: Command, name: &str| {
        process
            .spawn()
            .map_err(|e| CliError::Replay(format!("{name}: {e}")))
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
        process
            .args(REDIS_ARGS)
            .args(["--port", "0", "--unixsocket"])
            .arg(&socket);
        process
            .stdout(log_file(&dir, "redis.log")?)
            .stderr(log_file(&dir, "redis.err")?);
        servers.processes.push(spawn(process, "redis-server")?);
        let cli = server.with_file_name("redis-cli");
        let command = argv(&[cli.as_os_str(), "-s".as_ref(), socket.as_os_str()]);
        servers.redis = Some(RedisServer {
            address: Address::Unix(socket),
            command,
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
    postgres
        .arg("-D")
        .arg(&data)
        .arg("-k")
        .arg(dir)
        .args(["-c", "listen_addresses="]);
    postgres
        .args(POSTGRES_FAST.split(' '))
        .stdout(log_file(dir, "postgres.log")?);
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
