use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

use reproit_engine::bridge::{Fault, Store};
use reproit_engine::seed::Recorded;
use reproit_record::{System, config};

use super::super::tests::{
    App, PG_REDIS, a_stopped_server_is_an_outage, open, redis_address, seeds_and_forwards,
};
use super::super::{Address, Local, Servers, mysql, reach, stores::Stores};
use super::{Exec, local};

/// The first byte of the answer to a Postgres `SSLRequest`, and the protocol
/// version in the MySQL greeting, through `stream`.
fn first_bytes(stream: &mut (impl std::io::Read + std::io::Write), store: Store) -> u8 {
    if store == Store::Postgres {
        stream.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").unwrap();
        let mut reply = [0_u8; 1];
        std::io::Read::read_exact(stream, &mut reply).unwrap();
        return reply[0];
    }
    let mut greeting = [0_u8; 5];
    std::io::Read::read_exact(stream, &mut greeting).unwrap();
    greeting[4]
}

/// Decision 340: on the `Exec` route of a remote endpoint, the CLI reaches
/// each server only through a relay in its container: the app's streams,
/// the loopback port of `[seeded] migrate`, and the check after ready. A
/// local daemon on that route proves it. A server that closes its
/// connection closes the stream, and a stopped one is a fault.
#[test]
fn container_servers_seed_and_forward_through_a_relay() {
    let Ok(mut daemon) = reach::container_tool(true) else {
        eprintln!("skipped: no Docker or Podman");
        return;
    };
    daemon.route = reach::Route::Exec;
    let none = (config::Seeded::default(), Recorded::default());
    let mut servers = Servers::new().unwrap();
    servers
        .run(&none.0, PG_REDIS, &none.1, Ok(&daemon))
        .unwrap();
    assert!(matches!(redis_address(&servers), Address::Exec(_)));
    // The probe with no input tells a server from a port with no server.
    let Address::Exec(pg) = servers.sql.as_ref().unwrap().address.clone() else {
        panic!("a relay");
    };
    let Address::Exec(redis) = redis_address(&servers).clone() else {
        panic!("a relay");
    };
    for exec in [&pg, &redis] {
        exec.probe(reach::REACH_TIMEOUT).unwrap();
    }
    let missing = Exec {
        store: Store::Mysql,
        ..pg
    };
    let error = missing.probe(reach::REACH_TIMEOUT).unwrap_err();
    assert_ne!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    seeds_and_forwards(&servers);
    let pg = servers.sql.as_ref().unwrap().address.clone();
    let mut app = App::new(vec![(Store::Postgres, "Postgres", pg)]);
    assert_eq!(
        first_bytes(&mut open(&app.bridge(Store::Postgres)), Store::Postgres),
        b'N'
    );
    let (fault, mut kept) = (Fault::default(), Vec::new());
    let Local::Tcp(at) = local(redis_address(&servers), "Redis", &fault, &mut kept).unwrap() else {
        panic!("a loopback port");
    };
    let mut redis = TcpStream::connect(&at).unwrap();
    redis
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    redis.write_all(b"GET session:1\r\nQUIT\r\n").unwrap();
    let mut reply = Vec::new();
    std::io::Read::read_to_end(&mut redis, &mut reply).unwrap();
    assert_eq!(reply, b"$1\r\n7\r\n+OK\r\n");
    drop(kept);
    assert_eq!(fault.first(), None);
    a_stopped_server_is_an_outage(&mut servers);

    let mut mysql = Servers::new().unwrap();
    let stores = Stores {
        sql: Some(System::Mysql),
        redis: false,
        mongodb: false,
    };
    mysql.run(&none.0, stores, &none.1, Ok(&daemon)).unwrap();
    // The copy of the template and the load of its dump run in one `mysql` call.
    let template = "CREATE DATABASE t; CREATE TABLE t.x (n INT); INSERT INTO t.x VALUES (7);";
    mysql.sql(None, template).unwrap();
    mysql.template = Some("t".into());
    mysql::create(&mysql, "u", "").unwrap();
    assert_eq!(mysql.sql(None, "SELECT n FROM u.x;").unwrap().trim(), "7");
    // With no `[seeded] migrate` there is no template, and the run starts empty.
    mysql.template = None;
    mysql::create(&mysql, "v", "DROP DATABASE IF EXISTS u;\n").unwrap();
    let left = "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA IN ('u', 'v');";
    assert_eq!(mysql.sql(None, left).unwrap().trim(), "0");
    // A batch still names the statement that failed.
    let error = mysql::create(&mysql, "w", "SELECT 1;\nSELEC 2;\n").unwrap_err();
    assert!(error.to_string().contains("at line 2"), "{error}");
    let at = mysql.sql.as_ref().unwrap().address.clone();
    let mut app = App::new(vec![(Store::Mysql, "MySQL", at)]);
    assert_eq!(
        first_bytes(&mut open(&app.bridge(Store::Mysql)), Store::Mysql),
        10
    );
    assert_eq!(app.server.seeded_calls().fault, None);
}

/// Decision 353: a probe through `exec -i` with no input ran on in 1 or 2 of
/// 300 tries under load, because Docker kept its input open, and a ready
/// MongoDB failed its check. The probe now runs with no `-i`, so its end does
/// not wait for the end of an input.
#[test]
fn a_probe_waits_for_no_input() {
    for store in [Store::Postgres, Store::Mysql, Store::Redis, Store::Mongodb] {
        let exec = Exec {
            tool: "docker".into(),
            container: "c".into(),
            store,
        };
        let command = exec.command(false);
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args[..2], ["exec", "c"], "{store:?}");
        assert!(!args.iter().any(|arg| arg == "-i"), "{store:?}: {args:?}");
    }
}
