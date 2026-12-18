//! The MySQL proxy against a real MySQL 8.4 in Docker, driven by a real client (`mysql_async`):
//! record a text query and a prepared statement with a NULL parameter, check that the server
//! never sees the tag, replay with no upstream socket, diverge on an unrecorded query, and record
//! over upstream TLS, and replay one op alone on a new connection. Without Docker the test prints that it was skipped.
// The server runs in a Linux Docker container, which the Windows job does not run.
#![cfg(not(windows))]

mod common;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, start};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use reproit_proxy::{Attribution, Ca, Mode, MysqlProxy, UpstreamTls};
use reproit_record::{Body, Call};

const IMAGE: &str = "mysql:8.4";
type Rows = Vec<(i32, Option<String>)>;

/// A MySQL container that stops (and so is removed) when the test ends, also on a panic.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["stop", "-t", "2", &self.0]).output();
    }
}

fn docker(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// A CA, and a server certificate for 127.0.0.1 that it signed, in `dir`. Returns the CA PEM.
fn write_certs(dir: &std::path::Path) -> String {
    let ca = Ca::generate().unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let issuer = rcgen::Issuer::from_ca_cert_pem(
        &ca.cert_pem,
        rcgen::KeyPair::from_pem(&ca.key_pem).unwrap(),
    )
    .unwrap();
    let params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    std::fs::create_dir_all(dir).unwrap();
    for (name, pem) in
        [("ca.pem", &ca.cert_pem), ("cert.pem", &cert.pem()), ("key.pem", &key.serialize_pem())]
    {
        std::fs::write(dir.join(name), pem).unwrap();
    }
    ca.cert_pem
}

fn url(addr: &str) -> String {
    format!("mysql://root:pw@{addr}/shop?prefer_socket=false")
}

async fn connect(addr: &str) -> Conn {
    Conn::new(Opts::from_url(&url(addr)).unwrap()).await.unwrap()
}

/// Starts MySQL with the test certificates and waits until it takes connections.
async fn start_mysql(certs: &std::path::Path) -> Option<(Container, String)> {
    let mount = format!("{}:/certs:ro", certs.display());
    let args = ["run", "-d", "--rm", "-p", "127.0.0.1::3306", "-e", "MYSQL_ROOT_PASSWORD=pw"];
    let args = [&args[..], &["-e", "MYSQL_DATABASE=shop", "-v", &mount, IMAGE]].concat();
    let tls = ["--ssl-ca=/certs/ca.pem", "--ssl-cert=/certs/cert.pem", "--ssl-key=/certs/key.pem"];
    let container = Container(docker(&[&args[..], &tls[..]].concat())?);
    let addr = docker(&["port", &container.0, "3306/tcp"])?;
    for _ in 0..180 {
        let opts = Opts::from_url(&url(&addr)).unwrap();
        if let Ok(conn) = Conn::new(opts).await {
            conn.disconnect().await.unwrap();
            return Some((container, addr));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{IMAGE} did not start");
}

/// The same app work in record and replay: a tagged text query and a tagged prepared statement
/// with a NULL parameter.
async fn workload(addr: &str) -> (Rows, Rows) {
    let mut conn = connect(addr).await;
    let text: Rows =
        conn.query("/*reproit:op1*/ SELECT id, name FROM t ORDER BY id").await.unwrap();
    let sql = "/*reproit:op2*/ SELECT id, name FROM t WHERE id > ? OR name <=> ? ORDER BY id";
    let prepared: Rows = conn.exec(sql, (2, None::<String>)).await.unwrap();
    conn.disconnect().await.unwrap();
    (text, prepared)
}

#[tokio::test]
async fn mysql_record_replay_and_upstream_tls() {
    if docker(&["info", "--format", "{{.ServerVersion}}"]).is_none() {
        eprintln!("SKIPPED mysql_live: Docker is not available, so no MySQL server ran");
        return;
    }
    let certs = std::env::temp_dir().join(format!("reproit-mysql-{}", std::process::id()));
    let ca_pem = write_certs(&certs);
    let (_container, server) = start_mysql(&certs).await.expect("docker run");
    let mut admin = connect(&server).await;
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(20))",
        "INSERT INTO t VALUES (1, 'a'), (2, NULL), (3, 'c')",
        "SET GLOBAL log_output = 'TABLE'",
        "SET GLOBAL general_log = 1",
        // Empties the caching_sha2_password cache: the next login runs the full exchange.
        "FLUSH PRIVILEGES",
    ] {
        admin.query_drop(sql).await.unwrap();
    }

    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: server.clone(), tls: None };
    let (addr, stats) = start(MysqlProxy { mode }, &hub).await;
    let recorded = workload(&addr.to_string()).await;
    let want: Rows = vec![(1, Some("a".into())), (2, None), (3, Some("c".into()))];
    assert_eq!(recorded, (want.clone(), want[1..].to_vec()));
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.fail_open), (1, 0));

    // The server ran the statements without the tags.
    let log: Vec<String> = admin
        .query(
            "SELECT CAST(argument AS CHAR) FROM mysql.general_log WHERE command_type <> 'Connect'",
        )
        .await
        .unwrap();
    assert!(log.iter().any(|sql| sql == "SELECT id, name FROM t ORDER BY id"), "{log:?}");
    assert!(log.iter().all(|sql| !sql.contains("/*reproit")), "{log:?}");
    let effects = hub.effects();
    let op = |id: &str| Attribution::Op(id.to_owned().try_into().unwrap());
    let find = |execute, params: &[Option<Body>]| {
        let found = effects.iter().find(|(_, effect, _)| {
            matches!(&effect.call, Call::Mysql { sql, params: p, execute: e }
                if sql.starts_with("SELECT id, name FROM t") && *e == execute && p == params)
        });
        found.map(|(attribution, _, support)| (attribution.clone(), *support)).unwrap()
    };
    assert_eq!(find(true, &[]), (op("op1"), false));
    assert_eq!(find(false, &[]), (Attribution::Dropped, true), "prepare is support");
    let params = [Some(Body::from_bytes(&2i64.to_le_bytes())), None];
    assert_eq!(find(true, &params), (op("op2"), false), "execute keeps the prepare's tag");

    // Replay: the same rows with no server at all, then a divergence.
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(MysqlProxy { mode: Mode::Replay }, &replay_hub).await;
    assert_eq!(workload(&addr.to_string()).await, recorded);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 0));
    let mut conn = connect(&addr.to_string()).await;
    let err = conn.query_drop("SELECT 42").await.unwrap_err().to_string();
    assert!(err.contains("reproit replay diverged"), "{err}");
    assert_eq!(stats.snapshot().divergent_replies, 1);

    // Regression: op2 ran on a connection that was set up before it, as in a warm pool. A fresh
    // replay process connects again, and the driver's setup SQL must come from support.
    let setup = |(_, e, _): &&(_, reproit_record::Effect, _)| matches!(&e.call, Call::Mysql { sql, .. } if sql.starts_with("SELECT @@"));
    assert!(effects.iter().find(setup).is_some_and(|(_, _, support)| *support), "{effects:?}");
    let (addr, stats) =
        start(MysqlProxy { mode: Mode::Replay }, &FakeHub::replaying_op(&hub, &op("op2"))).await;
    let mut conn = connect(&addr.to_string()).await;
    let sql = "/*reproit:op2*/ SELECT id, name FROM t WHERE id > ? OR name <=> ? ORDER BY id";
    let rows: Rows = conn.exec(sql, (2, None::<String>)).await.unwrap();
    assert_eq!((rows, stats.snapshot().divergent_replies), (recorded.1.clone(), 0));

    // Upstream TLS: the app talks plaintext to the proxy, the server sees a TLS session. The
    // login uses caching_sha2_password fast authentication: the full exchange needs the app to
    // send the password in clear text, which it does not do to a plaintext proxy.
    let tls = Arc::new(UpstreamTls::new("127.0.0.1", Some(ca_pem.as_bytes())).unwrap());
    let mode = Mode::Record { upstream: server.clone(), tls: Some(tls) };
    let (addr, stats) = start(MysqlProxy { mode }, &Arc::new(FakeHub::default())).await;
    let mut conn = connect(&addr.to_string()).await;
    let sql = "SELECT VARIABLE_VALUE FROM performance_schema.session_status \
               WHERE VARIABLE_NAME = 'Ssl_cipher'";
    let cipher: Option<String> = conn.query_first(sql).await.unwrap();
    assert!(cipher.is_some_and(|c| !c.is_empty()), "the server session uses TLS");
    conn.disconnect().await.unwrap();
    assert_eq!(stats.snapshot().fail_open, 0);
    admin.disconnect().await.unwrap();
    std::fs::remove_dir_all(&certs).unwrap();
    eprintln!("RAN mysql_live against {IMAGE}");
}
