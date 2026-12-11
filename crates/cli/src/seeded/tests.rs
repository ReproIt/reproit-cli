use serde_json::{Value, json};

use reproit_engine::bridge::{Address as Bridged, Bridge};
use reproit_engine::matcher::Matcher;

use super::*;
use reproit_record::System;

impl Servers {
    /// `start_on` with the daemon that `images` allows, for the tests.
    pub(crate) fn start(
        seeded: &config::Seeded,
        stores: Stores,
        of: &Recorded,
        images: bool,
    ) -> Result<Servers, CliError> {
        Servers::start_on(seeded, stores, of, &reach::container_tool(images))
    }
}

impl mongodb::Mongo {
    /// `start_on` with the daemon that `containers` allows, for the tests.
    pub(crate) fn start(
        capture: &Capture,
        file: &config::Seeded,
        machine: Option<OsString>,
        containers: bool,
    ) -> Result<mongodb::Mongo, CliError> {
        let daemon = reach::container_tool(containers);
        mongodb::Mongo::start_on(capture, file, machine, &daemon)
    }
}

fn capture() -> Capture {
    let outcome = json!({"status": 200, "headers": [], "body": {"encoding": "empty"},
        "body_digest": "sha256:0", "error": null});
    let origin = |name: &str| json!({"name": name, "table": "items", "column": name});
    let rows =
        json!([{"id": 1, "name": "widget", "stock": 4}, {"id": 2, "name": "gizmo", "stock": 0}]);
    let read = json!({"seq": 0, "kind": "database", "call_key": "k", "end": "result",
        "call": {"sql": "SELECT id, name, stock FROM items WHERE id <= $1", "params": [2]},
        "result": {"ok": {"rows": rows, "origins": [origin("id"), origin("name"), origin("stock")]}}});
    let session = json!({"seq": 1, "kind": "cache", "call_key": "k", "end": "result",
        "call": {"command": "GET", "args": ["session:1"]}, "result": {"ok": "7"}});
    let operation = |id: &str, kind: &str, effects: Value| {
        json!({"id": id, "name": id,
        "parent": null, "kind": kind, "input": {}, "effects": effects, "outcome": outcome})
    };
    let mut target = operation("h1", "task", json!([read, session]));
    target["input"] = json!({});
    serde_json::from_value(json!({"format": 2, "id": "f-1", "label": "failure",
        "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
        "captured_at_ms": 0,
        "replayability": {"state": "complete"}, "startup": operation("startup", "startup", json!([])),
        "prefix": [], "target": target, "expected": outcome, "children": [], "ported": null}))
    .unwrap()
}

/// The stores of most tests here: Postgres and Redis.
pub(super) const PG_REDIS: Stores = Stores {
    sql: Some(System::Postgres),
    redis: true,
    mongodb: false,
};

/// The run's own containers of `stores`, as when each shared server is busy
/// (decision 349): a test that stops them or counts them needs its own.
pub(super) fn own(stores: Stores) -> Result<Servers, CliError> {
    let mut servers = Servers::new()?;
    let daemon = reach::container_tool(true);
    let none = (config::Seeded::default(), Recorded::default());
    servers.run(
        &none.0,
        stores,
        &none.1,
        daemon.as_ref().map_err(String::as_str),
    )?;
    Ok(servers)
}

pub(super) fn redis_address(servers: &Servers) -> &Address {
    &servers.redis.as_ref().unwrap().address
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
/// through the channel and the bridges that the app uses. A masked value is no member of its
/// enum, so the seed makes the enum column text (decision 297).
pub(super) fn seeds_and_forwards(servers: &Servers) {
    servers.sql(None, "CREATE DATABASE t;").unwrap();
    let schema_sql = "CREATE TYPE size AS ENUM ('s', 'm'); \
        CREATE TABLE items (id bigserial PRIMARY KEY, name text NOT NULL, \
        stock integer NOT NULL, note text NOT NULL, size size NOT NULL DEFAULT 's'); \
        INSERT INTO items (name, stock, note) VALUES ('startup', 99, 'from startup');";
    servers.sql(Some("t"), schema_sql).unwrap();
    let schema = Schema::parse(&servers.sql(Some("t"), SCHEMA_QUERY).unwrap()).unwrap();
    let mut capture = capture();
    let reproit_record::End::Result { result } = &mut capture.target.effects[0].end else {
        panic!("the read has a result");
    };
    let read = &mut result["ok"];
    let mask = format!("redacted-{}", "0".repeat(32));
    read["rows"][0]["size"] = json!(mask);
    let origin = json!({"name": "size", "table": "items", "column": "size"});
    read["origins"].as_array_mut().unwrap().push(origin);
    let plan = Recorded::of(&capture).plan(&schema);
    assert_eq!(plan.incomplete, None);
    servers.sql(Some("t"), &plan.sql).unwrap();
    servers.redis(&plan.redis).unwrap();
    let rows = servers
        .sql(
            Some("t"),
            "SELECT id, name, stock, note, size FROM items ORDER BY id;",
        )
        .unwrap();
    // The recorded row replaces the startup row, and the column no read
    // returned keeps the startup value (an upsert writes only what it has).
    assert_eq!(
        rows.trim(),
        format!("1|widget|4|from startup|{mask}\n2|gizmo|0||s")
    );
    let next = servers.sql(
        Some("t"),
        "INSERT INTO items (name, stock, note, size) VALUES ('n', 1, '', 'm'::size) \
         RETURNING id;",
    );
    assert_eq!(next.unwrap().trim(), "3");
    let pg = (
        Store::Postgres,
        "Postgres",
        servers.sql.as_ref().unwrap().address.clone(),
    );
    let redis = (Store::Redis, "Redis", redis_address(servers).clone());
    let mut app = App::new(vec![pg, redis]);
    let (pg, redis) = (app.bridge(Store::Postgres), app.bridge(Store::Redis));
    if Command::new("psql").arg("--version").output().is_ok() {
        let mut psql = Command::new("psql");
        #[cfg(unix)]
        let Bridged::Unix(socket) = &pg;
        #[cfg(unix)]
        psql.arg("-h").arg(socket.parent().unwrap());
        #[cfg(windows)]
        let Bridged::Tcp(at) = &pg;
        #[cfg(windows)]
        psql.args(["-h", "127.0.0.1", "-p", &at.port().to_string()]);
        let count = run(psql.args([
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
    let mut redis = open(&redis);
    redis.write_all(b"GET session:1\r\n").unwrap();
    let mut reply = [0_u8; 7];
    std::io::Read::read_exact(&mut redis, &mut reply).unwrap();
    assert_eq!(&reply, b"$1\r\n7\r\n");
    assert_eq!(app.server.seeded_calls().fault, None);
}

/// The app's side of a seeded run: the replay server with the forward of
/// the CLI to `to`, and the bridges of the app, as `Run::prepare` and the
/// SDK make them.
pub(super) struct App {
    pub(super) server: ReplayServer,
    dir: tempfile::TempDir,
    bridges: Vec<(Store, Bridge)>,
}

impl App {
    pub(super) fn new(to: Vec<(Store, &'static str, Address)>) -> App {
        let dir = tempfile::tempdir().unwrap();
        let capture = capture();
        let socket = dir.path().join("r.sock");
        let server = ReplayServer::bind(&socket, "t".into(), Matcher::new(&capture)).unwrap();
        server.forward_seeded(forward(to));
        let bridges = Vec::new();
        App {
            server,
            dir,
            bridges,
        }
    }

    pub(super) fn bridge(&mut self, store: Store) -> Bridged {
        let hello = ["t", "test", "0"].map(str::to_owned);
        let socket = self.dir.path().join("r.sock");
        let bridge = Bridge::start(store, self.dir.path(), (socket, hello)).unwrap();
        let address = bridge.address().clone();
        self.bridges.push((store, bridge));
        address
    }

    /// The first fault, after a bounded wait for one.
    fn fault(&self) -> Option<String> {
        for _ in 0..500 {
            if let Some(fault) = self.server.seeded_calls().fault {
                return Some(fault);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

pub(super) fn open(address: &Bridged) -> impl std::io::Read + std::io::Write + use<> {
    address.open().unwrap()
}

/// Opens one connection of the app to `store` through its bridge, writes a
/// Postgres SSL request, and gives what came back.
fn exchange(app: &mut App, store: Store) -> Vec<u8> {
    let mut driver = app.bridge(store).open().unwrap();
    driver
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let _ = driver.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f");
    let mut reply = Vec::new();
    let _ = std::io::Read::read_to_end(&mut driver, &mut reply);
    reply
}

/// A loopback server that echoes each connection and keeps it open.
fn echo_server() -> Address {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut copy = stream.try_clone().unwrap();
                let _ = std::io::copy(&mut &stream, &mut copy);
            });
        }
    });
    Address::Tcp(address)
}

/// A seeded stream as a bridge opens it, with the token of the run.
fn seeded_stream(app: &App, store: &str) -> UnixStream {
    let mut stream = UnixStream::connect(app.dir.path().join("r.sock")).unwrap();
    let hello = serde_json::json!({"type": "hello", "token": "t", "sdk": "test",
        "version": "0", "channel": "seeded", "store": store});
    reproit_engine::serve::write_frame(&mut stream, &hello).unwrap();
    stream
}

/// Decision 338: the CLI forwards the bytes of a seeded stream to the
/// server of its store and back.
#[test]
fn the_forward_carries_bytes_both_ways() {
    let mut app = App::new(vec![(Store::Mongodb, "MongoDB", echo_server())]);
    let mut stream = seeded_stream(&app, "mongodb");
    stream.write_all(b"ping").unwrap();
    let mut reply = [0_u8; 4];
    std::io::Read::read_exact(&mut stream, &mut reply).unwrap();
    assert_eq!(&reply, b"ping");
    assert_eq!(exchange_echo(&mut app), b"\0\0\0\x08\x04\xd2\x16\x2f");
    assert_eq!(app.server.seeded_calls().fault, None);
}

/// Through the bridge of the app, the SSL request comes back from the echo.
fn exchange_echo(app: &mut App) -> Vec<u8> {
    let mut driver = open(&app.bridge(Store::Mongodb));
    driver.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").unwrap();
    let mut reply = [0_u8; 8];
    std::io::Read::read_exact(&mut driver, &mut reply).unwrap();
    reply.to_vec()
}

/// The CLI serves `CONNECTIONS` streams of a store at once. One more is a
/// fault (decision 183).
#[test]
fn the_forward_records_a_stream_over_its_limit() {
    let app = App::new(vec![(Store::Redis, "Redis", echo_server())]);
    let mut held = Vec::new();
    for _ in 0..reproit_engine::bridge::CONNECTIONS {
        let mut stream = seeded_stream(&app, "redis");
        stream.write_all(b"x").unwrap();
        std::io::Read::read_exact(&mut stream, &mut [0_u8; 1]).unwrap();
        held.push(stream);
    }
    assert_eq!(app.server.seeded_calls().fault, None);
    let _over = seeded_stream(&app, "redis");
    let fault = app.fault().expect("a fault");
    assert!(
        fault.contains("more than 64 connections to the seeded Redis"),
        "{fault}"
    );
}

/// A stream to a store that does not run is closed with a fault.
#[test]
fn a_stream_to_a_store_that_does_not_run_is_a_fault() {
    let mut app = App::new(vec![(Store::Redis, "Redis", echo_server())]);
    assert_eq!(exchange(&mut app, Store::Mysql), b"");
    let fault = app.fault().expect("a fault");
    assert!(
        fault.contains("stream to mysql, which does not run"),
        "{fault}"
    );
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
        unread: None,
        found: None,
    };
    let reason = "the read".to_owned();
    let unrecorded = Some(stop);
    let end = ReplayEnd::Diverged(Divergence { reason, unrecorded });
    let incomplete = Comparison::new(Verdict::Incomplete, "the read");
    let (named, comparison) = name_first_left(&capture, &calls, end.clone(), incomplete);
    assert_eq!(named.unrecorded().map(|u| &u.call), Some(&write));
    let first = "the read\nreplay first left the recording at cache SET [\"session:1\",\"8\"]";
    assert!(
        comparison.detail.starts_with(first),
        "{}",
        comparison.detail
    );
    // A proven verdict stays as it is.
    let fixed = Comparison::new(Verdict::Fixed, "fixed");
    let (_, same) = name_first_left(&capture, &calls, end, fixed.clone());
    assert_eq!(same, fixed);
}

/// Decision 264: a prefix operation that replay ended left the recording by
/// design. Its write was named as the first call that left, and it became
/// the stop, with a hint about database reads. The call that decided the
/// verdict is the stop now.
#[test]
fn an_ended_prefix_operation_is_not_the_first_call_that_left() {
    use reproit_engine::serve::Divergence;
    use reproit_record::Call;

    let mut capture = capture();
    for effect in &mut capture.target.effects {
        effect.call_key = effect.call.key();
    }
    let mut ended = capture.target.clone();
    ended.id = OperationId::try_from("h0".to_owned()).unwrap();
    ended.effects.clear();
    capture.prefix.push(ended.clone());
    let (h0, h1) = (&ended.id, &capture.target.id);
    // The target holds this read, so the ended operation made it once more.
    let held = capture.target.effects[1].call.clone();
    let args = vec![json!("session:1"), json!("8")];
    let write = Call::Cache {
        command: "SET".into(),
        args,
    };
    let live = |operation_id: &OperationId, seq| SeededCall {
        operation_id: operation_id.clone(),
        seq,
        call: write.clone(),
        result: json!({"ok": "OK"}),
    };
    let ended_at = || vec![Divergence::at("h0: GET".into(), h0, &held, None)];
    let outcome = ReplayEnd::Outcome {
        outcome: capture.target.outcome.clone(),
        handled: true,
        peak_memory_bytes: None,
    };
    let after = |end: ReplayEnd| ReplayEnd::AfterPrefixDivergence {
        prefix: ended_at(),
        end: Box::new(end),
    };
    let diverged = Comparison::new(Verdict::Diverged, "the target gave fixed");
    let (named, comparison) =
        name_first_left(&capture, &[live(h0, 0)], after(outcome), diverged.clone());
    assert_eq!(comparison, diverged);
    assert_eq!(
        named.deciding().map(|u| (&u.operation, &u.call)),
        Some((h0, &held))
    );
    // A call of the target diverged: it decided, so it is the stop.
    let target = Divergence::at("h1: SET".into(), h1, &write, None);
    let end = after(ReplayEnd::Diverged(target));
    let calls = [live(h0, 0), live(h1, 1)];
    let (named, comparison) = name_first_left(&capture, &calls, end, diverged.clone());
    assert_eq!(comparison, diverged);
    assert_eq!(
        named.deciding().map(|u| (&u.operation, &u.call)),
        Some((h1, &write))
    );
}

/// Opens one app connection through the channel to `to`, and gives the
/// fault that the forward records.
fn connect_through_channel(to: &Address) -> Option<String> {
    let mut app = App::new(vec![(Store::Postgres, "Postgres", to.clone())]);
    exchange(&mut app, Store::Postgres);
    app.fault()
}

/// Trial 12: the CLI in a container could not reach the sockets of the
/// seeded containers. The app got `ECONNRESET`, and the run gave
/// `different_failure`, a verdict about the code.
#[test]
fn a_forward_that_cannot_reach_its_server_records_a_fault() {
    let dir = tempfile::tempdir().unwrap();
    let gone = Address::Unix(dir.path().join("no-server.sock"));
    let fault = connect_through_channel(&gone).expect("a fault");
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
            system: System::Postgres,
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
pub(super) fn a_stopped_server_is_an_outage(servers: &mut Servers) {
    servers.stop();
    let cause = outage(None, servers.alive(), &[]).expect("an outage");
    assert!(cause.contains("postgres"), "{cause}");
    let fault = connect_through_channel(&servers.sql.as_ref().unwrap().address);
    let fault = fault.expect("a fault");
    assert!(fault.contains("seeded Postgres"), "{fault}");
}

#[test]
fn container_servers_seed_and_forward() {
    match own(PG_REDIS) {
        Ok(mut servers) => {
            seeds_and_forwards(&servers);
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
        mysql: None,
        redis: Some(bin.path().join("redis-server")),
        mongodb: None,
        migrate: None,
    };
    let Err(error) = Servers::start(&seeded, PG_REDIS, &Recorded::default(), false) else {
        panic!("a directory without pg_ctl must be refused");
    };
    assert!(error.to_string().contains("no pg_ctl"), "{error}");
}

#[test]
fn local_servers_seed_and_forward() {
    let (Ok(bin), Ok(redis)) = (
        std::env::var("REPROIT_TEST_PG_BIN"),
        std::env::var("REPROIT_TEST_REDIS"),
    ) else {
        eprintln!("skipped: set REPROIT_TEST_PG_BIN and REPROIT_TEST_REDIS to local binaries");
        return;
    };
    let seeded = config::Seeded {
        postgres: Some(bin.into()),
        mysql: None,
        redis: Some(redis.into()),
        mongodb: None,
        migrate: None,
    };
    let mut servers = Servers::start(&seeded, PG_REDIS, &Recorded::default(), false).unwrap();
    seeds_and_forwards(&servers);
    // A clean stop, not a kill, so Postgres frees its shared memory.
    let ended = servers.stop();
    assert!(ended[0].success(), "postgres ended with {}", ended[0]);
}

/// Trial 13: the CI machine and the developer's machine keep Postgres and
/// Redis in other places, and `reproit.toml` is committed. The machine's
/// variables take the place of the file's paths, and a wrong value is an
/// error that names the variable.
#[test]
fn machine_paths_take_the_place_of_the_file_and_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    let redis = dir.path().join("redis-server");
    std::fs::write(&redis, "").unwrap();
    let file = config::Seeded {
        postgres: Some("/file/pg".into()),
        mysql: None,
        redis: Some("/file/redis-server".into()),
        mongodb: None,
        migrate: Some("migrate".into()),
    };
    let os = |path: &Path| Some(path.as_os_str().to_owned());
    let machine = with_machine_paths(&file, [os(dir.path()), None, os(&redis)]).unwrap();
    assert_eq!(machine.postgres.as_deref(), Some(dir.path()));
    assert_eq!(machine.redis.as_deref(), Some(redis.as_path()));
    assert_eq!(machine.migrate.as_deref(), Some("migrate"));
    let only_file = with_machine_paths(&file, [None, None, None]).unwrap();
    assert_eq!(only_file.postgres.as_deref(), Some(Path::new("/file/pg")));
    let wrong = [
        (Some(OsString::new()), None, ENV_POSTGRES_BIN),
        (os(&redis), None, ENV_POSTGRES_BIN),
        (None, os(dir.path()), ENV_REDIS_SERVER),
        (None, Some("redis-server".into()), ENV_REDIS_SERVER),
    ];
    for (postgres, redis, name) in wrong {
        let error = with_machine_paths(&file, [postgres, None, redis]).unwrap_err();
        assert!(error.to_string().starts_with(name), "{error}");
    }
}

/// The child of `a_killed_run_is_cleaned_up_by_the_next_run`: it starts the
/// seeded servers as `reproit <id>` does, then waits to be killed.
#[test]
#[ignore = "a child process of another test"]
fn seeded_servers_until_killed() {
    let _servers = own(PG_REDIS);
    std::thread::sleep(Duration::from_secs(300));
}

/// Kills the child process when the test ends, also on a failure.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = (self.0.kill(), self.0.wait());
    }
}

/// Decision 295: a killed seeded run leaves its containers and its folder.
/// Another run keeps them while the killed CLI runs, and removes them once it
/// has ended. A normal run leaves no folder.
#[test]
fn a_killed_run_is_cleaned_up_by_the_next_run() {
    let docker = Command::new("docker").arg("info").output();
    if !docker.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: Docker does not run");
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args([
        "--ignored",
        "--exact",
        "seeded::tests::seeded_servers_until_killed",
    ]);
    let mut child = Killed(
        child
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let label = format!("label=reproit.seeded.pid={pid}");
    let containers = || run(Command::new("docker").args(["ps", "-a", "-q", "--filter", &label]));
    let prefix = format!("reproit-seeded-p{pid}-");
    let folders = || {
        let all = std::fs::read_dir(std::env::temp_dir()).unwrap().flatten();
        let named = |name: &std::ffi::OsStr| name.to_string_lossy().starts_with(&prefix);
        all.filter(|entry| named(&entry.file_name())).count()
    };
    let left = || (containers().lines().count(), folders());
    // The container of another host on a shared daemon, whose PID has ended
    // here, stays (decisions 295 and 340).
    let other = "run -d --rm --label reproit.seeded.pid=999999 --label \
                 reproit.seeded.host=another-host.invalid docker.io/library/redis:7-alpine";
    let other = run(Command::new("docker").args(other.split(' ')));
    let deadline = Instant::now() + READY_TIMEOUT;
    while left() != (2, 1) {
        assert!(Instant::now() < deadline, "the child left {:?}", left());
        assert!(child.0.try_wait().unwrap().is_none(), "the child ended");
        std::thread::sleep(Duration::from_millis(200));
    }
    let normal = |label: &str| {
        let servers = Servers::start(
            &config::Seeded::default(),
            PG_REDIS,
            &Recorded::default(),
            true,
        );
        let servers = servers.unwrap();
        let folder = servers.dir.path().to_owned();
        drop(servers);
        assert!(
            !folder.exists(),
            "{label}: a normal run left {}",
            folder.display()
        );
    };
    normal("while the child runs");
    assert_eq!(left(), (2, 1), "a live run lost its containers or folder");
    // SIGKILL, or TerminateProcess on Windows, gives the child no turn to clean up, so what it left is the
    // (2, 1) above. No check here: a parallel test that starts seeded servers
    // sweeps leftovers of ended runs too, and may remove them first.
    drop(child);
    normal("after the child was killed");
    assert_eq!(left(), (0, 0), "the next run did not clean up");
    let kept = run(Command::new("docker")
        .args(["ps", "-q", "--no-trunc", "--filter"])
        .arg(format!("id={other}")));
    run(Command::new("docker").args(["rm", "-f", "-v", &other]));
    assert_eq!(kept, other, "the container of another host was removed");
}

/// Trial 47: local binaries are needed only for the stores that the capture
/// used, and the error names only those.
#[test]
fn local_mode_needs_only_the_binaries_of_the_stores_used() {
    let none = config::Seeded::default();
    let redis_only = Stores {
        redis: true,
        ..Stores::default()
    };
    let Err(error) = Servers::start(&none, redis_only, &Recorded::default(), false) else {
        panic!("Redis with no binary must be refused");
    };
    let text = error.to_string();
    assert!(text.contains("local Redis binaries"), "{text}");
    assert!(text.contains(ENV_REDIS_SERVER), "{text}");
    assert!(
        !text.contains("Postgres") && !text.contains(ENV_POSTGRES_BIN),
        "{text}"
    );
    let mysql_only = Stores {
        sql: Some(System::Mysql),
        ..Stores::default()
    };
    let Err(error) = Servers::start(&none, mysql_only, &Recorded::default(), false) else {
        panic!("MySQL with no binary must be refused");
    };
    let text = error.to_string();
    assert!(
        text.contains("local MySQL binaries") && text.contains(ENV_MYSQL_BIN),
        "{text}"
    );
    assert!(!text.contains("Redis"), "{text}");
    // A Postgres directory without pg_ctl fails on Postgres, not on a missing Redis.
    let bin = tempfile::tempdir().unwrap();
    let postgres = config::Seeded {
        postgres: Some(bin.path().into()),
        ..config::Seeded::default()
    };
    let postgres_only = Stores {
        sql: Some(System::Postgres),
        ..Stores::default()
    };
    let Err(error) = Servers::start(&postgres, postgres_only, &Recorded::default(), false) else {
        panic!("an empty Postgres directory must be refused");
    };
    assert!(error.to_string().contains("no initdb"), "{error}");
    // A capture with no SQL or Redis call needs no binary and no container.
    for stores in [
        Stores::default(),
        Stores {
            mongodb: true,
            ..Stores::default()
        },
    ] {
        let servers = Servers::start(&none, stores, &Recorded::default(), true).unwrap();
        assert!(servers.sql.is_none() && servers.redis.is_none());
        assert!(servers.stop_commands.is_empty());
        servers.alive().unwrap();
    }
}

/// Trial 47: with Docker, each store set starts only its own containers.
/// The containers end with the servers.
#[test]
fn containers_start_only_the_stores_used() {
    let docker = Command::new("docker").arg("info").output();
    if !docker.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: Docker does not run");
        return;
    }
    let only = |sql, redis| Stores {
        sql,
        redis,
        mongodb: false,
    };
    let sets = [
        (only(Some(System::Postgres), false), "-postgres"),
        (only(Some(System::Mysql), false), "-mysql"),
        (only(None, true), "-redis"),
    ];
    for (stores, suffix) in sets {
        let servers = own(stores);
        let servers = servers.unwrap_or_else(|e| panic!("{suffix}: {e}"));
        assert_eq!(servers.sql.as_ref().map(|s| s.system), stores.sql);
        assert_eq!(servers.redis.is_some(), stores.redis);
        let names: Vec<String> = servers.stop_commands[0]
            .get_args()
            .skip(3)
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        assert!(names.len() == 1 && names[0].ends_with(suffix), "{names:?}");
        servers.alive().unwrap();
        drop(servers);
        let left = run(Command::new("docker")
            .args(["ps", "-a", "-q", "--filter"])
            .arg(format!("name={}", names[0])));
        assert!(left.is_empty(), "{suffix}: the container stayed");
    }
}

const M_CUSTOMER: &str = "redacted-11111111111111111111111111111111";
const M_OTHER: &str = "redacted-22222222222222222222222222222222";
const M_DATE: &str = "redacted-33333333333333333333333333333333";
const M_ACCOUNT: &str = "redacted-44444444444444444444444444444444";
const M_EMAIL: &str = "redacted-55555555555555555555555555555555@redacted.invalid";

/// A capture whose target made these reads, each as (SQL, rows, table, columns).
fn reads_capture(system: System, reads: &[(&str, Value, &str, &[&str])]) -> Capture {
    let mut capture = capture();
    let effects = reads
        .iter()
        .enumerate()
        .map(|(seq, (sql, rows, table, names))| {
            let origin = |name: &&str| json!({"name": name, "table": table, "column": name});
            let origins: Vec<Value> = names.iter().map(origin).collect();
            let system = system.to_string().to_ascii_lowercase();
            json!({"seq": seq, "kind": "database", "call_key": "k", "end": "result",
            "call": {"system": system, "sql": sql, "params": []},
            "result": {"ok": {"rows": rows, "origins": origins}}})
        });
    capture.target.effects = serde_json::from_value(Value::Array(effects.collect())).unwrap();
    capture
}

/// The SDK's view of the stand-in file that the seed writes.
fn stand_in_of(plan: &Plan, mask: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stand-ins.json");
    write_stand_ins(&path, &plan.stand_ins).unwrap();
    let table = reproit_engine::serve::read_stand_ins(&path)
        .unwrap()
        .unwrap();
    table
        .get(mask)
        .cloned()
        .unwrap_or_else(|| panic!("no stand-in of {mask}"))
}

/// Starts the seeded server of `system` in a container, or `None` without Docker.
fn sql_server(system: System) -> Option<Servers> {
    let stores = Stores {
        sql: Some(system),
        redis: false,
        mongodb: false,
    };
    match Servers::start(
        &config::Seeded::default(),
        stores,
        &Recorded::default(),
        true,
    ) {
        Ok(servers) => Some(servers),
        Err(error) if error.to_string().contains("needs Docker") => None,
        Err(error) => panic!("{error}"),
    }
}

/// Decision 325 on Postgres 17: a masked `uuid` key with a foreign key join,
/// a masked `integer` key with a foreign key join, and a masked `date` seed
/// as stand-ins of their types. The schema keeps its types and foreign keys,
/// and the app's parameter, bound as its stand-in, passes a `$1::uuid` cast.
/// Before, the seed made the `uuid` columns `text`, and the cast refused the
/// mask with "invalid input syntax for type uuid".
#[test]
fn postgres_seeds_typed_stand_ins_that_keep_joins_and_casts() {
    let Some(servers) = sql_server(System::Postgres) else {
        eprintln!("skipped: no Docker or Podman");
        return;
    };
    // The database of this run's slot on the shared server (decision 349).
    let t = servers.named("t");
    servers.sql(None, &format!("CREATE DATABASE {t};")).unwrap();
    let schema_sql = "CREATE TABLE customers (id uuid PRIMARY KEY, email text NOT NULL UNIQUE, \
          born date); \
        CREATE TABLE orders (id int PRIMARY KEY, \
          customer_id uuid NOT NULL REFERENCES customers (id)); \
        CREATE TABLE accounts (id int PRIMARY KEY, opened date NOT NULL); \
        CREATE TABLE payments (id int PRIMARY KEY, \
          account_id int NOT NULL REFERENCES accounts (id)); \
        CREATE TABLE people (id int PRIMARY KEY, email text NOT NULL UNIQUE);";
    servers.sql(Some(t.as_str()), schema_sql).unwrap();
    let schema = Schema::parse(&servers.sql(Some(t.as_str()), SCHEMA_QUERY).unwrap()).unwrap();
    let capture = reads_capture(
        System::Postgres,
        &[
            (
                "SELECT id, email, born FROM customers",
                json!([
                    [M_CUSTOMER, M_EMAIL, M_DATE],
                    [M_OTHER, "b@example.com", null]
                ]),
                "customers",
                &["id", "email", "born"],
            ),
            (
                "SELECT id, customer_id FROM orders",
                json!([[5, M_CUSTOMER], [6, M_OTHER]]),
                "orders",
                &["id", "customer_id"],
            ),
            (
                "SELECT id, opened FROM accounts",
                json!([[M_ACCOUNT, M_DATE], [1, "2020-01-02"]]),
                "accounts",
                &["id", "opened"],
            ),
            (
                "SELECT id, account_id FROM payments",
                json!([[7, M_ACCOUNT], [8, 1]]),
                "payments",
                &["id", "account_id"],
            ),
            // Decision 319: an unread unique column gets a stand-in per row.
            (
                "SELECT id FROM people",
                json!([[1], [2]]),
                "people",
                &["id"],
            ),
        ],
    );
    let plan = Recorded::of(&capture).plan(&schema);
    assert_eq!(plan.incomplete, None);
    servers.sql(Some(t.as_str()), &plan.sql).unwrap();
    let ask = |sql: &str| {
        servers
            .sql(Some(t.as_str()), sql)
            .unwrap()
            .trim()
            .to_owned()
    };
    let types = "SELECT string_agg(format_type(atttypid, atttypmod), ',' \
        ORDER BY attname, attrelid::regclass::text) \
        FROM pg_attribute WHERE attrelid IN ('customers'::regclass, 'orders'::regclass) \
        AND attname IN ('id', 'customer_id', 'born');";
    assert_eq!(ask(types), "date,uuid,uuid,integer");
    assert_eq!(
        ask("SELECT count(*) FROM pg_constraint WHERE contype = 'f';"),
        "2"
    );
    let joined = "SELECT count(*) FROM orders o JOIN customers c ON c.id = o.customer_id;";
    assert_eq!(ask(joined), "2");
    let paid = "SELECT count(*) FROM payments p JOIN accounts a ON a.id = p.account_id;";
    assert_eq!(ask(paid), "2");
    // One original has one stand-in in two tables.
    assert_eq!(
        ask("SELECT count(*) FROM customers c JOIN accounts a ON a.opened = c.born;"),
        "1"
    );
    assert_eq!(
        ask("SELECT email FROM customers WHERE email LIKE '%@redacted.invalid';"),
        M_EMAIL
    );
    let key = stand_in_of(&plan, M_CUSTOMER);
    let cast = format!(
        "PREPARE q(text) AS SELECT email FROM customers WHERE id = $1::uuid; EXECUTE q('{key}');"
    );
    assert_eq!(ask(&cast), M_EMAIL);
    let account = stand_in_of(&plan, M_ACCOUNT);
    let by_int = format!(
        "PREPARE p(text) AS SELECT id FROM payments WHERE account_id = $1::int; \
         EXECUTE p('{account}');"
    );
    assert_eq!(ask(&by_int), "7");
    let people = "SELECT string_agg(email, ',' ORDER BY id) FROM people;";
    assert_eq!(ask(people), "reproit-stand-in-1,reproit-stand-in-2");
}

/// Decision 325 on MySQL 8.4: a masked `INT` key with a foreign key join, a
/// masked `DATE`, `DATETIME`, and `DECIMAL` seed as stand-ins of their
/// types. MySQL refuses to change the type of a column that a foreign key
/// uses, so nothing changes a type. Before, the seed stopped with "Incorrect
/// integer value".
#[test]
fn mysql_seeds_typed_stand_ins_that_keep_joins() {
    let Some(servers) = sql_server(System::Mysql) else {
        eprintln!("skipped: no Docker or Podman");
        return;
    };
    // The database of this run's slot on the shared server (decision 349).
    let t = servers.named("t");
    servers.sql(None, &format!("CREATE DATABASE {t};")).unwrap();
    let schema_sql = "CREATE TABLE accounts (id INT PRIMARY KEY, opened DATE NOT NULL, \
          seen DATETIME, balance DECIMAL(10,2)); \
        CREATE TABLE payments (id INT PRIMARY KEY AUTO_INCREMENT, account_id INT NOT NULL, \
          FOREIGN KEY (account_id) REFERENCES accounts (id)); \
        CREATE TABLE people (id INT PRIMARY KEY, email VARCHAR(80) NOT NULL UNIQUE);";
    servers.sql(Some(t.as_str()), schema_sql).unwrap();
    let schema_text = servers
        .sql(Some(t.as_str()), seed::MYSQL_SCHEMA_QUERY)
        .unwrap();
    let schema = Schema::parse(&schema_text).unwrap();
    let capture = reads_capture(
        System::Mysql,
        &[
            (
                "SELECT id, opened, seen, balance FROM accounts",
                json!([
                    [M_ACCOUNT, M_DATE, M_OTHER, M_CUSTOMER],
                    [1, "2020-01-02", "2020-01-02 03:04:05", "3.50"]
                ]),
                "accounts",
                &["id", "opened", "seen", "balance"],
            ),
            (
                "SELECT id, account_id FROM payments",
                json!([[7, M_ACCOUNT], [8, 1]]),
                "payments",
                &["id", "account_id"],
            ),
            (
                "SELECT id FROM people",
                json!([[1], [2]]),
                "people",
                &["id"],
            ),
        ],
    );
    let plan = Recorded::of(&capture).plan(&schema);
    assert_eq!(plan.incomplete, None);
    servers.sql(Some(t.as_str()), &plan.sql).unwrap();
    let ask = |sql: &str| {
        servers
            .sql(Some(t.as_str()), sql)
            .unwrap()
            .trim()
            .to_owned()
    };
    let types = "SELECT GROUP_CONCAT(DATA_TYPE ORDER BY COLUMN_NAME) FROM \
        information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'accounts';";
    assert_eq!(ask(types), "decimal,int,date,datetime");
    let keys = "SELECT COUNT(*) FROM information_schema.REFERENTIAL_CONSTRAINTS \
        WHERE CONSTRAINT_SCHEMA = DATABASE();";
    assert_eq!(ask(keys), "1");
    let paid = "SELECT COUNT(*) FROM payments p JOIN accounts a ON a.id = p.account_id;";
    assert_eq!(ask(paid), "2");
    let account = stand_in_of(&plan, M_ACCOUNT);
    let bound = format!(
        "SET @a = '{account}'; PREPARE q FROM 'SELECT id FROM payments WHERE account_id = ?'; \
         EXECUTE q USING @a;"
    );
    assert_eq!(ask(&bound), "7");
    let opened = stand_in_of(&plan, M_DATE);
    let dated = format!("SELECT COUNT(*) FROM accounts WHERE opened = '{opened}';");
    assert_eq!(ask(&dated), "1");
    // The next ID is past the seeded ones, as for any seeded key.
    ask("INSERT INTO payments (account_id) VALUES (1);");
    assert_eq!(ask("SELECT MAX(id) FROM payments;"), "9");
    let people = "SELECT GROUP_CONCAT(email ORDER BY id) FROM people;";
    assert_eq!(ask(people), "reproit-stand-in-1,reproit-stand-in-2");
}

/// Decision 350: a command made by `shared::exec` reads a script of the
/// byte count in its first input line while the input stays open, and output
/// without the end mark is an error, never a short answer.
#[cfg(unix)]
#[test]
fn an_exec_command_reads_its_script_and_its_output_must_end() {
    let prefix = shared::exec("docker", "c");
    // The mark of use goes to a folder of this test, not the machine's `/tmp`.
    let used = tempfile::tempdir().unwrap();
    let mark = prefix[6].replace("/tmp/", &format!("{}/", used.path().display()));
    let mark = mark.as_str();
    let run = |program: &[&str], input: &str| {
        let mut command = Command::new("sh");
        command.args(["-c", mark, "sh"]).args(program);
        output(&mut command, input, "test")
    };
    assert_eq!(run(&["cat"], "one\ntwo").unwrap(), "one\ntwo");
    assert!(run(&["false"], "x").is_err());
    let mut cut = Command::new("sh");
    let script = format!("head -n 1 > /dev/null; echo partial # {}", shared::DONE);
    cut.args(["-c", &script]);
    let error = output(&mut cut, "x", "test").unwrap_err().to_string();
    assert!(error.contains("ended before the command did"), "{error}");
}
