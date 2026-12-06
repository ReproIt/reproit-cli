//! The MySQL server of seeded replay (decision 227): the `mysql` image, or
//! the `[seeded] mysql` binaries. The app connects as `root` with no password
//! through the relay. Each run copies the template database with
//! `mysqldump`, because MySQL has no template databases.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use reproit_record::System;
use tempfile::TempDir;

use super::{Address, CliError, Servers, argv, local_redis, log_file, output};

/// The image of the seeded MySQL. 8.4 is the long-term release.
const IMAGE: &str = "mysql:8.4";
/// Where the server makes its socket in the container, on Linux.
pub(super) const SOCKET: &str = "/sock/mysqld.sock";
/// A temporary database needs no binary log and no flush at each commit.
const FAST: &str = "--skip-log-bin --mysqlx=OFF --innodb-flush-log-at-trx-commit=0";
/// The image and its arguments, split at spaces.
pub(super) fn image(linux: bool) -> String {
    let socket = if linux {
        format!(" --socket={SOCKET}")
    } else {
        String::new()
    };
    format!("{IMAGE} {FAST}{socket}")
}

/// The `mysql` command line of the container.
pub(super) fn client(tool: &str, container: &str, linux: bool) -> Vec<OsString> {
    let prefix = argv(&[tool, "exec", "-i", container]);
    let socket = linux.then(|| OsString::from(format!("--socket={SOCKET}")));
    let [client, ..] = lines(&prefix, &|program| program.into(), socket.as_ref());
    client
}

/// The `mysql` and `mysqladmin shutdown` command lines: each program after
/// `prefix`, with no option file, as `root`, at `socket`.
fn lines(
    prefix: &[OsString],
    program: &dyn Fn(&str) -> OsString,
    socket: Option<&OsString>,
) -> [Vec<OsString>; 2] {
    let line = |name: &str, extra: &[&str]| {
        let mut line = prefix.to_vec();
        line.push(program(name));
        line.extend(argv(&["--no-defaults", "--user=root"]));
        line.extend(socket.cloned());
        line.extend(argv(extra));
        line
    };
    // Batch output: no column names, no table lines, no escapes.
    [
        line("mysql", &["--batch", "--skip-column-names", "--raw"]),
        line("mysqladmin", &["shutdown"]),
    ]
}

/// A database for a run, as a copy of `template`: its tables and the rows
/// that `[seeded] migrate` wrote.
pub(super) fn create(servers: &Servers, database: &str, template: &str) -> Result<(), CliError> {
    // `mysqldump` sits next to `mysql` and takes the same connection options.
    let mut line = servers.sql_command.clone();
    let at = line.iter().position(|a| a == "--no-defaults").unwrap_or(1);
    line[at - 1] = Path::new(&line[at - 1]).with_file_name("mysqldump").into();
    line.truncate(
        line.iter()
            .position(|a| a == "--batch")
            .unwrap_or(line.len()),
    );
    let mut dump = Command::new(&line[0]);
    dump.args(&line[1..])
        .args(["--no-tablespaces", "--routines", "--triggers", template]);
    let script = output(&mut dump, "", "mysqldump")?;
    servers.sql(None, &format!("CREATE DATABASE `{database}`;"))?;
    servers.sql(Some(database), &script).map(drop)
}

/// A `DATABASE_URL` for `[seeded] migrate`, in the form that Prisma and
/// `sqlx` read.
pub(super) fn url(address: &Address, database: &str) -> String {
    match address {
        Address::Unix(socket) => {
            format!(
                "mysql://root@localhost/{database}?socket={}",
                socket.display()
            )
        }
        Address::Tcp(address) => format!("mysql://root@{address}/{database}"),
    }
}

/// MySQL and Redis from the `[seeded]` binaries, on Unix sockets only.
pub(super) fn local(bin: &Path, redis_server: &Path, dir: TempDir) -> Result<Servers, CliError> {
    let programs = ["mysqld", "mysql", "mysqldump", "mysqladmin"];
    if let Some(program) = programs.into_iter().find(|p| !bin.join(p).is_file()) {
        let reason = format!("[seeded] mysql has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
    let path = dir.path().to_owned();
    let (data, socket) = (path.join("data"), path.join("mysqld.sock"));
    let option = |name: &str, value: &Path| {
        let mut option = OsString::from(format!("--{name}="));
        option.push(value);
        option
    };
    let mut initialize = Command::new(bin.join("mysqld"));
    initialize.args([
        "--no-defaults",
        "--initialize-insecure",
        "--log-error-verbosity=1",
    ]);
    output(
        initialize.arg(option("datadir", &data)),
        "",
        "mysqld --initialize",
    )?;
    let (mut redis, redis_address, redis_command) = local_redis(redis_server, &path)?;
    let mut server = Command::new(bin.join("mysqld"));
    server
        .args(["--no-defaults", "--skip-networking"])
        .args(FAST.split(' '));
    server
        .arg(option("datadir", &data))
        .arg(option("socket", &socket));
    server
        .arg(option("pid-file", &path.join("mysqld.pid")))
        .arg(option("tmpdir", &path));
    let (out, err) = (log_file(&path, "mysql.log")?, log_file(&path, "mysql.err")?);
    let server = server.stdout(out).stderr(err).spawn();
    let mut processes = vec![server.map_err(|e| CliError::Replay(format!("mysqld: {e}")))?];
    let redis = redis.spawn().map(|redis| processes.push(redis));
    let program = |name: &str| bin.join(name).into_os_string();
    let [sql_command, admin] = lines(&[], &program, Some(&option("socket", &socket)));
    let mut stop_command = Command::new(&admin[0]);
    stop_command.args(&admin[1..]);
    let servers = Servers {
        system: System::Mysql,
        database: Address::Unix(socket),
        redis: redis_address,
        sql_command,
        redis_command,
        logs_command: None,
        stop_command,
        processes,
        mongodb: None,
        _dir: dir,
    };
    // A Redis error drops `servers`, which stops MySQL.
    redis.map_err(|e| CliError::Replay(format!("redis-server: {e}")))?;
    Ok(servers)
}
