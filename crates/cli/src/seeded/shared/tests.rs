//! Decision 349 with a real daemon: one server for two runs, never one of
//! another kind, separate databases and holds, the slot of a killed run, and
//! the idle stop.

use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use reproit_engine::seed::{MYSQL_HELD, POSTGRES_HELD, Recorded};
use reproit_record::{System, config};

use super::super::reach::{self, Daemon};
use super::super::stores::{RedisServer, Stores};
use super::super::{Address, Servers, argv, output};
use super::*;

const REDIS: &str = "docker.io/library/redis:7-alpine";
const MARK: &str = "DATABASE=";

fn daemon() -> Option<Daemon> {
    let daemon = reach::container_tool(true).ok();
    if daemon.is_none() {
        eprintln!("skipped: no Docker or Podman");
    }
    daemon
}

fn sql_only(system: System) -> Stores {
    Stores {
        sql: Some(system),
        ..Stores::default()
    }
}

fn shared(system: System) -> Servers {
    let none = (config::Seeded::default(), Recorded::default());
    Servers::start(&none.0, sql_only(system), &none.1, true).unwrap()
}

/// Starts a Redis whose watcher stops it after `idle`, as a lease does, and
/// waits until it answers, as `Servers::start` does. Before, a test sent its
/// first command before Redis listened and got "Connection refused".
fn redis(daemon: &Daemon, idle: Duration) -> impl FnMut(&str, &Lease) -> Result<(), CliError> {
    let tool = daemon.tool;
    move |name, lease| {
        let mut run = Command::new(tool);
        run.args(["run", "-d", "--rm", "--name", name])
            .args(labels(lease));
        run.args(watched(&[REDIS, "redis-server"], idle));
        output(&mut run, "", "run")?;
        let mut servers = Servers::new()?;
        let mut command = exec(tool, name);
        command.push("redis-cli".to_owned());
        // The wait reaches Redis only through `command`, in the container.
        servers.redis = Some(RedisServer {
            address: Address::Tcp(String::new()),
            command: argv(&command),
            lease: None,
        });
        servers.wait_ready()
    }
}

fn running(tool: &str, name: &str) -> bool {
    let inspect = ["inspect", "--format", "{{.State.Running}}", name];
    output(Command::new(tool).args(inspect), "", "inspect").is_ok_and(|s| s.trim() == "true")
}

/// Two runs at once start one server, each with its own slot. A kind with
/// another image never reuses it. Before, each run started its own container.
#[test]
fn two_runs_start_one_server_and_another_kind_gets_its_own() {
    let Some(daemon) = daemon() else { return };
    let kind = format!("test {} {REDIS}", std::process::id());
    let started = AtomicUsize::new(0);
    let leases: Vec<Lease> = std::thread::scope(|scope| {
        let one = || {
            let mut start = redis(&daemon, IDLE);
            let mut counted = |name: &str, lease: &Lease| {
                started.fetch_add(1, Ordering::SeqCst);
                start(name, lease)
            };
            lease(&daemon, &kind, (1, 2), WAIT, &mut counted)
                .unwrap()
                .unwrap()
        };
        let runs = [scope.spawn(one), scope.spawn(one)];
        runs.map(|run| run.join().unwrap()).into()
    });
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "two runs started two servers"
    );
    assert_eq!(leases[0].name, leases[1].name);
    assert_ne!(leases[0].slot, leases[1].slot);
    assert!(running(daemon.tool, &leases[0].name));
    // Both slots are in use, so a third run gets no lease within its wait.
    let mut full = |_: &str, _: &Lease| panic!("a full server started again");
    let none = Duration::ZERO;
    assert!(
        lease(&daemon, &kind, (1, 2), none, &mut full)
            .unwrap()
            .is_none()
    );
    let other = format!("{kind}:other");
    let mut start = redis(&daemon, IDLE);
    let fresh = lease(&daemon, &other, (1, 2), WAIT, &mut start)
        .unwrap()
        .unwrap();
    assert_ne!(
        fresh.name, leases[0].name,
        "a server of another kind was reused"
    );
    for name in [&leases[0].name, &fresh.name] {
        let _ = output(
            Command::new(daemon.tool).args(["rm", "-f", "-v", name]),
            "",
            "rm",
        );
    }
}

/// A server with no command of a CLI for its idle time stops, and the next
/// lease starts a new one. A command in the container resets the count.
#[test]
fn an_idle_server_stops_itself() {
    let Some(daemon) = daemon() else { return };
    let kind = format!("idle {} {REDIS}", std::process::id());
    let idle = Duration::from_secs(4);
    let tool = daemon.tool;
    // Only the container: the session below waits for Redis.
    let mut start = |name: &str, lease: &Lease| {
        let mut run = Command::new(tool);
        run.args(["run", "-d", "--rm", "--name", name])
            .args(labels(lease));
        output(run.args(watched(&[REDIS, "redis-server"], idle)), "", "run").map(drop)
    };
    let lease = lease(&daemon, &kind, (1, 1), WAIT, &mut start)
        .unwrap()
        .unwrap();
    let name = lease.name.clone();
    drop(lease);
    // A user that keeps the server busy: one session of the CLI's `exec`
    // waits until Redis answers, then sends a command each 500 ms for the
    // idle time and 2 s more. It writes the use marker each 500 ms, as each
    // `exec` of the CLI does. A separate `docker exec` for each command
    // started more than 4 s apart on the loaded Windows VM, so the server
    // stopped between two of them. Before its first marker, the server has
    // the ready limit (decision 389).
    let rounds = (idle + Duration::from_secs(2)).as_millis() / 500;
    let busy = format!(
        "w=0; until [ \"$(redis-cli PING 2>/dev/null)\" = PONG ]; do : > {USED}; \
         w=$((w+1)); [ $w -lt 120 ] || exit 2; sleep 0.5; done; i=0; while [ $i -lt {rounds} ]; \
         do : > {USED}; [ \"$(redis-cli PING)\" = PONG ] || exit 1; i=$((i+1)); sleep 0.5; done; \
         echo used"
    );
    let mut line = exec(tool, &name);
    line.extend(["sh".to_owned(), "-c".to_owned(), busy]);
    let used = output(
        Command::new(&line[0]).args(&line[1..]),
        "",
        "a busy session",
    );
    assert_eq!(used.unwrap().trim(), "used", "a used server stopped");
    let deadline = Instant::now() + idle * 4;
    while running(daemon.tool, &name) {
        assert!(Instant::now() < deadline, "the idle server still runs");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Regression: the idle time counted from the container start, so a server
/// whose first `docker exec` came after its idle time (Docker Desktop under
/// load) stopped before anyone used it, and the run waited 60 s for Redis.
/// The idle time now counts from the first use.
#[test]
fn a_server_that_nobody_used_yet_outlives_its_idle_time() {
    let Some(daemon) = daemon() else { return };
    let idle = Duration::from_secs(4);
    let name = format!("reproit-seeded-unused-{}", std::process::id());
    let mut run = Command::new(daemon.tool);
    run.args(["run", "-d", "--rm", "--name", &name])
        .args(reach::labels());
    output(run.args(watched(&[REDIS, "redis-server"], idle)), "", "run").unwrap();
    // The first command comes later than the idle time.
    std::thread::sleep(idle + Duration::from_secs(3));
    let mut line = exec(daemon.tool, &name);
    line.extend(["redis-cli".to_owned(), "PING".to_owned()]);
    let ping = output(Command::new(&line[0]).args(&line[1..]), "", "redis-cli");
    let _ = output(
        Command::new(daemon.tool).args(["rm", "-f", &name]),
        "",
        "rm",
    );
    assert_eq!(ping.unwrap().trim(), "PONG", "the unused server stopped");
}

/// The Redis and SQL waits see a container that stopped and fail at once
/// with the reason, as the MongoDB wait does. Before, they waited 60 s.
#[test]
fn a_stopped_container_fails_the_ready_wait_at_once() {
    let Some(daemon) = daemon() else { return };
    let name = format!("reproit-seeded-gone-{}", std::process::id());
    let mut servers = Servers::new().unwrap();
    let mut command = exec(daemon.tool, &name);
    command.push("redis-cli".to_owned());
    servers.redis = Some(RedisServer {
        address: Address::Tcp(String::new()),
        command: argv(&command),
        lease: None,
    });
    let started = Instant::now();
    let error = servers.wait_ready().unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(30), "{error}");
    assert!(
        error.contains("Redis did not start: the `--rm` container stopped"),
        "{error}"
    );
}

/// Two runs on one shared SQL server: each reads only its own databases,
/// and the hold of one is not the hold of the other. Before, the hold check
/// counted the advisory or user locks of the whole server.
#[test]
fn parallel_runs_on_one_server_are_isolated() {
    if daemon().is_none() {
        return;
    }
    for system in [System::Postgres, System::Mysql] {
        let (a, b) = std::thread::scope(|scope| {
            let (a, b) = (
                scope.spawn(|| shared(system)),
                scope.spawn(|| shared(system)),
            );
            (a.join().unwrap(), b.join().unwrap())
        });
        let name = |s: &Servers| {
            s.sql
                .as_ref()
                .and_then(|sql| sql.lease.as_ref())
                .unwrap()
                .name
                .clone()
        };
        assert_eq!(name(&a), name(&b), "{system}");
        let (db_a, db_b) = (a.named("run0"), b.named("run0"));
        assert_ne!(db_a, db_b);
        for (servers, db, value) in [(&a, &db_a, "a"), (&b, &db_b, "b")] {
            servers
                .sql(None, &format!("CREATE DATABASE {db};"))
                .unwrap();
            let table = format!("CREATE TABLE t (v text); INSERT INTO t VALUES ('{value}');");
            servers.sql(Some(db), &table).unwrap();
        }
        assert_eq!(a.sql(Some(&db_a), "SELECT v FROM t;").unwrap().trim(), "a");
        assert_eq!(b.sql(Some(&db_b), "SELECT v FROM t;").unwrap().trim(), "b");
        let (held, lock) = match system {
            System::Mysql => (
                MYSQL_HELD,
                "SELECT GET_LOCK(CONCAT('reproit_pending_', DATABASE()), 0);\n",
            ),
            _ => (POSTGRES_HELD, "BEGIN;\nSELECT pg_advisory_lock(253);\n"),
        };
        let mut session = hold(&b, &db_b, lock);
        let granted = |s: &Servers, db: &str| s.sql(Some(db), held).unwrap().trim().to_owned();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !["1", "t"].contains(&granted(&b, &db_b).as_str()) {
            assert!(
                Instant::now() < deadline,
                "{system}: the hold was not granted"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let other = granted(&a, &db_a);
        assert!(
            ["0", "f"].contains(&other.as_str()),
            "{system}: run a saw the hold of b"
        );
        let _ = (session.kill(), session.wait());
        drop(a);
        // The ended run left no database, and the other run kept its own.
        let list = match system {
            System::Mysql => "SHOW DATABASES;",
            _ => "SELECT datname FROM pg_database;",
        };
        let left = b.sql(None, list).unwrap();
        assert!(
            !left.contains(&db_a) && left.contains(&db_b),
            "{system}: {left}"
        );
    }
}

/// A session in `database` that keeps `script` and its locks until it is killed.
fn hold(servers: &Servers, database: &str, script: &str) -> Child {
    let (mut command, _) = servers.client(Some(database)).unwrap();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    // A session streams its input, as `Servers::hold` does.
    let first = head(&command, None).unwrap_or_default();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all((first + script).as_bytes())
        .unwrap();
    child
}

/// The child of `the_next_run_steps`: a seeded run with its template
/// database, until it is killed.
#[test]
#[ignore = "a child process of another test"]
fn a_shared_run_until_killed() {
    let servers = shared(System::Postgres);
    let database = servers.named("seed_template");
    servers
        .sql(None, &format!("CREATE DATABASE {database};"))
        .unwrap();
    println!("{MARK}{database}");
    std::thread::sleep(Duration::from_secs(300));
}

/// A killed run never drops its databases. A run while it lives keeps them,
/// and the first run after it removes them, whatever slot that run gets.
/// Each other run on the same server can also take or clean the slot first,
/// as another test or the tests of another checkout on this host. So the
/// steps run with their own temporary folder, which gives them their own key
/// and server.
#[test]
fn a_killed_runs_databases_are_removed_by_the_next_run() {
    if daemon().is_none() {
        return;
    }
    // A short folder keeps the sockets of the `Mount` route in the path limit.
    let temp = tempfile::Builder::new().prefix("rs").tempdir().unwrap();
    in_child("the_next_run_steps", Some(temp.path()));
}

/// The child of `a_killed_runs_databases_are_removed_by_the_next_run`.
#[test]
#[ignore = "a child process of another test"]
fn the_next_run_steps() {
    use std::io::{BufRead as _, BufReader};
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--ignored", "--exact", "--nocapture"]);
    child.arg("seeded::shared::tests::a_shared_run_until_killed");
    let mut child = child
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let database = lines
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix(MARK).map(str::to_owned));
    let database = database.expect("the child made no database");
    let exists = |servers: &Servers| {
        let list = servers
            .sql(None, "SELECT datname FROM pg_database;")
            .unwrap();
        list.lines().any(|line| line.trim() == database)
    };
    let live = shared(System::Postgres);
    assert!(exists(&live), "a run removed the database of a live run");
    drop(live);
    let _ = (child.kill(), child.wait());
    let next = shared(System::Postgres);
    let left = exists(&next);
    let name = next.sql.as_ref().and_then(|sql| sql.lease.as_ref());
    let name = name.unwrap().name.clone();
    drop(next);
    let rm = ["rm", "-f", "-v", name.as_str()];
    let _ = output(Command::new(daemon().unwrap().tool).args(rm), "", "rm");
    assert!(!left, "the next run left the database of a killed run");
}

/// Decision 350: the sweep of ended runs removed a stopped shared server
/// while a lease started it again, and the new start found its name in use.
/// The sweep now removes one only while no run holds a slot of it or starts it.
/// A child process shares each open lock of its parent until it runs its
/// program, so a lock that this process frees can stay held while another
/// test starts a process. The steps run in a child with one test thread.
#[test]
fn a_stopped_shared_server_is_idle_only_while_no_run_holds_it() {
    in_child("the_idle_steps_in_one_thread", None);
}

/// Runs the ignored test `name` of this module in a child of the test binary
/// with one test thread, with `temp` as its temporary folder when given.
fn in_child(name: &str, temp: Option<&std::path::Path>) {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--ignored", "--exact", "--test-threads=1"]);
    child.arg(format!("seeded::shared::tests::{name}"));
    if let Some(temp) = temp {
        // Unix reads `TMPDIR`, and Windows reads `TMP`, then `TEMP`.
        for var in ["TMPDIR", "TMP", "TEMP"] {
            child.env(var, temp);
        }
    }
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The child of `a_stopped_shared_server_is_idle_only_while_no_run_holds_it`:
/// no other test thread of this process starts a process.
#[test]
#[ignore = "a child process of another test"]
fn the_idle_steps_in_one_thread() {
    let key = format!("test-{}-0", crate::app::random_token());
    let dir = std::env::temp_dir().join(format!("{FOLDER}{key}"));
    std::fs::create_dir_all(&dir).unwrap();
    let slot = locked(&dir.join("slot-0"), false).unwrap().unwrap();
    assert!(idle(&key).is_none(), "a run holds its slot");
    drop(slot);
    let start = locked(&dir.join("start"), false).unwrap().unwrap();
    assert!(idle(&key).is_none(), "a run starts it");
    drop(start);
    let held = idle(&key).expect("no run holds it");
    assert!(
        locked(&dir.join("start"), false).unwrap().is_none(),
        "the sweep holds the start"
    );
    drop(held);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Decision 350: with every slot of the pool in use, a run started its own
/// server, so the servers on one engine had no bound. With one run more than
/// the pool, the extra run waits for a slot and no run starts another server.
#[test]
fn one_run_more_than_the_pool_waits_for_a_slot() {
    let Some(daemon) = daemon() else { return };
    let kind = format!("wait {} {REDIS}", std::process::id());
    let mut start = redis(&daemon, IDLE);
    let first = lease(&daemon, &kind, (1, 1), WAIT, &mut start)
        .unwrap()
        .unwrap();
    let name = first.name.clone();
    let never = || |_: &str, _: &Lease| -> Result<(), CliError> { panic!("another server") };
    let short = Duration::from_millis(500);
    assert!(
        lease(&daemon, &kind, (1, 1), short, &mut never())
            .unwrap()
            .is_none()
    );
    let waited = std::thread::scope(|scope| {
        let waiter = scope.spawn(|| lease(&daemon, &kind, (1, 1), WAIT, &mut never()));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!waiter.is_finished(), "the extra run did not wait");
        drop(first);
        waiter.join().unwrap().unwrap().unwrap()
    });
    assert_eq!(
        waited.name, name,
        "the extra run did not take the free slot"
    );
    drop(waited);
    let _ = output(
        Command::new(daemon.tool).args(["rm", "-f", "-v", &name]),
        "",
        "rm",
    );
}
