//! The MySQL server of seeded replay (decision 227): the `mysql` image, or
//! the `[seeded] mysql` binaries. The app connects as `root` with no password
//! through the replay channel. Each run copies the template database with
//! `mysqldump`, because MySQL has no template databases.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use super::stores::{LocalSql, SqlServer, log_file};
use super::{CliError, Local, Servers, argv, output};
use reproit_record::System;

/// The image of the seeded MySQL. 8.4 is the long-term release.
const IMAGE: &str = "docker.io/library/mysql:8.4";
/// Where the server makes its socket in the container, on the `Mount` route.
pub(super) const SOCKET: &str = "/sock/mysqld.sock";
/// A temporary database needs no binary log and no flush at each commit.
const FAST: &str = "--skip-log-bin --mysqlx=OFF --innodb-flush-log-at-trx-commit=0";
/// The `run` options of the container: its data folder in memory. The image's
/// first start writes a new data folder with many syncs, and on the disk of a
/// Docker Desktop VM that took half of a 40 s start (Windows). A temporary
/// database needs no disk. `mode=1777` lets the server write it as the CLI's
/// user on the `Mount` route.
pub(super) const RUN: [&str; 2] = ["--tmpfs", "/var/lib/mysql:mode=1777,size=2g"];
/// The image and its arguments, split at spaces.
pub(super) fn image(mounted: bool) -> String {
    let socket = if mounted {
        format!(" --socket={SOCKET}")
    } else {
        String::new()
    };
    format!("{IMAGE} {FAST}{socket}")
}

/// The `mysql` command line of the container, after `prefix`, which runs a program there.
pub(super) fn client(prefix: &[OsString], mounted: bool) -> Vec<OsString> {
    let socket = mounted.then(|| OsString::from(format!("--socket={SOCKET}")));
    let [client, ..] = lines(prefix, &|program| program.into(), socket.as_ref());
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

/// A database for a run, as a copy of the template that `[seeded] migrate`
/// filled, in one `mysql` call. `gone` drops the database of the run before.
pub(super) fn create(servers: &Servers, database: &str, gone: &str) -> Result<(), CliError> {
    let create = format!("{gone}CREATE DATABASE `{database}`;\nUSE `{database}`;\n");
    let Some(template) = &servers.template else {
        return servers.sql(None, &create).map(drop);
    };
    // `mysqldump` sits next to `mysql` and takes the same connection options.
    let mut line = servers.sql_server()?.command.clone();
    let at = line.iter().position(|a| a == "--no-defaults").unwrap_or(1);
    line[at - 1] = Path::new(&line[at - 1]).with_file_name("mysqldump").into();
    let batch = line.iter().position(|a| a == "--batch");
    line.truncate(batch.unwrap_or(line.len()));
    let mut dump = Command::new(&line[0]);
    dump.args(&line[1..])
        .args(["--no-tablespaces", "--routines", "--triggers", template]);
    let script = output(&mut dump, "", "mysqldump")?;
    servers.sql(None, &(create + &script)).map(drop)
}

/// A `DATABASE_URL` for `[seeded] migrate`, in the form that Prisma and
/// `sqlx` read.
pub(super) fn url(address: &Local, database: &str) -> String {
    match address {
        Local::Unix(socket) => {
            format!(
                "mysql://root@localhost/{database}?socket={}",
                socket.display()
            )
        }
        Local::Tcp(address) => format!("mysql://root@{address}/{database}"),
    }
}

/// MySQL from the `[seeded] mysql` binaries in `path`, on a Unix socket only.
pub(super) fn local_commands(bin: &Path, path: &Path) -> Result<LocalSql, CliError> {
    if let Some(warning) = case_warning(cfg!(windows)) {
        eprintln!("{warning}");
    }
    let programs = ["mysqld", "mysql", "mysqldump", "mysqladmin"];
    if let Some(program) = programs.into_iter().find(|p| !bin.join(p).is_file()) {
        let reason = format!("[seeded] mysql has no {program} in {}", bin.display());
        return Err(CliError::Replay(reason));
    }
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
    let mut server = Command::new(bin.join("mysqld"));
    server
        .args(["--no-defaults", "--skip-networking"])
        .args(FAST.split(' '));
    server
        .arg(option("datadir", &data))
        .arg(option("socket", &socket));
    server
        .arg(option("pid-file", &path.join("mysqld.pid")))
        .arg(option("tmpdir", path));
    let (out, err) = (log_file(path, "mysql.log")?, log_file(path, "mysql.err")?);
    server.stdout(out).stderr(err);
    let program = |name: &str| bin.join(name).into_os_string();
    let [command, admin] = lines(&[], &program, Some(&option("socket", &socket)));
    let mut stop = Command::new(&admin[0]);
    stop.args(&admin[1..]);
    let sql = SqlServer {
        system: System::Mysql,
        address: super::Address::Unix(socket),
        command,
        logs: None,
        lease: None,
    };
    Ok(((server, sql), stop))
}

/// MySQL on Windows keeps table names in lowercase and compares them with no
/// case (`lower_case_table_names=1`), and on Linux it keeps their case. A query
/// with `Orders` for a table `orders` passes here and fails on a Linux server.
fn case_warning(windows: bool) -> Option<&'static str> {
    windows.then_some(
        "warning: [seeded] mysql runs the local binaries on Windows, where table names \
         have no case. A table name with the wrong case passes here and fails on a \
         Linux server. Use Docker or Podman to replay with the case rules of Linux.",
    )
}

#[cfg(test)]
mod tests {
    use super::case_warning;

    #[test]
    fn local_mysql_on_windows_warns_that_table_names_have_no_case() {
        let warning = case_warning(true).unwrap();
        assert!(warning.contains("table names have no case"), "{warning}");
        assert!(warning.contains("Linux server"), "{warning}");
        assert_eq!(case_warning(false), None);
    }
}
