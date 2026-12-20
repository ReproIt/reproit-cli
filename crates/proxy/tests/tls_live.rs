//! Upstream TLS: real Postgres and Redis (scripts/e2e-services.sh) behind a TLS terminator with
//! a throwaway CA. Record goes through TLS while the app speaks plaintext, replay opens no
//! upstream socket, and a Postgres server that refuses TLS fails the app connection.
// The services come from scripts/e2e-services.sh, a bash script, so only Unix runs this file.
#![cfg(unix)]

mod common;

use std::process::Command;
use std::sync::Arc;

use common::{FakeHub, TestCa, encode_command, exchange, start};
use reproit_proxy::{Mode, PostgresProxy, RedisProxy, UpstreamTls};
use reproit_record::{Body, Call, PgStep, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};

/// TLS from the first byte (`rediss://`), or a Postgres `SSLRequest` answered `S` or `N`.
#[derive(Clone, Copy, PartialEq)]
enum Front {
    Direct,
    PgSsl,
    PgRefuse,
}

/// A TLS terminator in front of `backend`. Returns its address.
async fn terminator(backend: String, ca: &TestCa, front: Front) -> String {
    let acceptor = ca.acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let (acceptor, backend) = (acceptor.clone(), backend.clone());
            tokio::spawn(async move {
                if front != Front::Direct {
                    let mut request = [0u8; 8];
                    tcp.read_exact(&mut request).await.unwrap();
                    assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47], "an SSLRequest");
                    tcp.write_all(if front == Front::PgSsl { b"S" } else { b"N" }).await.unwrap();
                    if front == Front::PgRefuse {
                        return;
                    }
                }
                let mut tls = acceptor.accept(tcp).await.unwrap();
                let mut plain = TcpStream::connect(backend).await.unwrap();
                let _ = copy_bidirectional(&mut tls, &mut plain).await;
            });
        }
    });
    addr
}

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/e2e-services.sh");

/// Postgres and Redis from scripts/e2e-services.sh, stopped on drop.
struct Services {
    dir: tempfile::TempDir,
    pg: String,
    redis: String,
}

impl Services {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(SCRIPT).arg("start").arg(dir.path().join("svc")).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        // `NAME=scheme://[user@]host:port[/db]` to `host:port`.
        let addr = |name: &str| {
            let line = text.lines().find_map(|l| l.strip_prefix(name)).unwrap();
            let rest = line.split_once("://").unwrap().1;
            rest.rsplit('@').next().unwrap().split('/').next().unwrap().to_owned()
        };
        Self { pg: addr("DATABASE_URL="), redis: addr("REDIS_URL="), dir }
    }
}

impl Drop for Services {
    fn drop(&mut self) {
        let _ = Command::new(SCRIPT).arg("stop").arg(self.dir.path().join("svc")).status();
    }
}

/// Runs `psql` as the app, in plaintext to `addr` (`sslmode=disable`).
async fn psql(addr: std::net::SocketAddr, sql: &str) -> std::process::Output {
    let url = format!("postgres://app:secret@{addr}/shop?sslmode=disable");
    let args = ["-X", "-A", "-t", "-c", sql, &url];
    tokio::process::Command::new("psql").args(args).output().await.unwrap()
}

fn mode(upstream: String, ca: &TestCa) -> Mode {
    let tls = UpstreamTls::new("127.0.0.1", Some(ca.pem.as_bytes())).unwrap();
    Mode::Record { upstream, tls: Some(Arc::new(tls)) }
}

#[tokio::test]
async fn record_over_upstream_tls_then_replay_offline() {
    let services = Services::start();
    let ca = TestCa::new("127.0.0.1");

    // Postgres: SCRAM and a query through TLS, while psql talks plaintext to the proxy.
    let upstream = terminator(services.pg.clone(), &ca, Front::PgSsl).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(PostgresProxy { mode: mode(upstream, &ca) }, &hub).await;
    let out = psql(addr, "select 41 + 1").await;
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42", "{out:?}");
    let effects = hub.effects();
    assert_eq!(effects.len(), 2, "startup and one query");
    let step = PgStep { sql: "select 41 + 1".into(), params: vec![], execute: true };
    assert_eq!(effects[1].1.call, Call::Postgres { steps: vec![step] });
    let Reply::Postgres { wire } = &effects[1].1.reply else { panic!("not postgres") };
    assert!(wire.to_bytes().unwrap().windows(2).any(|w| w == b"42"));
    assert_eq!(stats.snapshot().upstream_connects, 1);
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy { mode: Mode::Replay }, &replay_hub).await;
    let out = psql(addr, "select 41 + 1").await;
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42", "{out:?}");
    assert_eq!((stats.snapshot().upstream_connects, stats.snapshot().divergent_replies), (0, 0));

    // Redis: `rediss://` upstream, RESP in plaintext from the app.
    let upstream = terminator(services.redis.clone(), &ca, Front::Direct).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(RedisProxy { mode: mode(upstream, &ca) }, &hub).await;
    let set = encode_command(&[&b"SET"[..], b"k", b"v"]);
    let get = encode_command(&[&b"GET"[..], b"k"]);
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &set, b"+OK\r\n").await, b"+OK\r\n");
    assert_eq!(exchange(&mut client, &get, b"$1\r\nv\r\n").await, b"$1\r\nv\r\n");
    let replies: Vec<Reply> = hub.effects().into_iter().map(|e| e.1.reply).collect();
    let wire = |s: &str| Reply::Redis { wire: Body::from_bytes(s.as_bytes()) };
    assert_eq!(replies, vec![wire("+OK\r\n"), wire("$1\r\nv\r\n")]);
    assert_eq!(stats.snapshot().upstream_connects, 1);
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(RedisProxy { mode: Mode::Replay }, &replay_hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &set, b"+OK\r\n").await, b"+OK\r\n");
    assert_eq!(exchange(&mut client, &get, b"$1\r\nv\r\n").await, b"$1\r\nv\r\n");
    assert_eq!((stats.snapshot().upstream_connects, stats.snapshot().divergent_replies), (0, 0));
}

#[tokio::test]
async fn postgres_server_without_tls_fails_like_sslmode_require() {
    let ca = TestCa::new("127.0.0.1");
    let upstream = terminator("127.0.0.1:1".to_owned(), &ca, Front::PgRefuse).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy { mode: mode(upstream, &ca) }, &hub).await;
    let out = psql(addr, "select 1").await;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("does not support SSL, but SSL is required"), "{stderr}");
    assert_eq!(hub.effects().len(), 0);
}

/// Regression: a Postgres server on TLS offers `SCRAM-SHA-256-PLUS`. The proxy relayed that offer
/// to libpq on its plaintext leg, and libpq refused the server ("offered SCRAM-SHA-256-PLUS
/// authentication over a non-SSL connection"). Now libpq gets only `SCRAM-SHA-256` and answers it.
#[tokio::test]
async fn libpq_is_not_offered_channel_binding_on_the_plaintext_leg() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let len = tcp.read_u32().await.unwrap() as usize;
        let mut startup = vec![0; len - 4];
        tcp.read_exact(&mut startup).await.unwrap();
        let body = [&10u32.to_be_bytes()[..], b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0"].concat();
        tcp.write_all(&reproit_proxy::encode_msg(b'R', &body)).await.unwrap();
        // The SASLInitialResponse starts with the mechanism the client chose.
        let mut head = [0u8; 5];
        tcp.read_exact(&mut head).await.unwrap();
        let mut rest = vec![0; u32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
        tcp.read_exact(&mut rest).await.unwrap();
        String::from_utf8_lossy(rest.split(|b| *b == 0).next().unwrap()).into_owned()
    });
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let out = psql(addr, "select 1").await;
    let mechanism = server.await.unwrap();
    assert_eq!(mechanism, "SCRAM-SHA-256", "{out:?}");
}
