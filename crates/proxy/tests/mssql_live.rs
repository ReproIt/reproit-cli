//! The SQL Server proxy against a real SQL Server 2022 in Docker, driven by a real TDS client
//! (`tiberius`): record a tagged batch, a parameterized query (`sp_executesql`), and an insert,
//! check that the server never sees the tags or the credentials in the capture, replay with no
//! upstream socket, diverge on an unrecorded query, and record over upstream TLS. Without
//! Docker, or on a CPU that cannot run the image, it skips (see `available`).
// The server runs in a Linux Docker container, which the Windows job does not run.
#![cfg(not(windows))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Container, FakeHub, docker_available, start};
use reproit_proxy::{Attribution, Mode, MssqlProxy, UpstreamTls};
use reproit_record::{Call, MssqlKind};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

const IMAGE: &str = "mcr.microsoft.com/mssql/server:2022-latest";
const PASSWORD: &str = "Reproit_Pw1";
type Rows = Vec<(i32, Option<String>)>;

/// The image runs on `x86_64` only. On other CPUs the test needs `REPROIT_MSSQL_LIVE=1`, for a
/// host that emulates it. A failed pull skips too, because the registry is not always reachable.
fn available() -> bool {
    let emulated = std::env::var_os("REPROIT_MSSQL_LIVE").is_some();
    if std::env::consts::ARCH != "x86_64" && !emulated {
        eprintln!("SKIPPED mssql_live: the SQL Server image needs x86_64");
        return false;
    }
    if !docker_available("mssql_live") {
        return false;
    }
    let pulled = std::process::Command::new("docker").args(["pull", "-q", IMAGE]).output();
    let ok = pulled.is_ok_and(|out| out.status.success());
    if !ok {
        eprintln!("SKIPPED mssql_live: cannot pull {IMAGE}");
    }
    ok
}

async fn connect(addr: &str) -> Client<Compat<TcpStream>> {
    let (host, port) = addr.rsplit_once(':').unwrap();
    let mut config = Config::new();
    config.host(host);
    config.port(port.parse().unwrap());
    config.authentication(AuthMethod::sql_server("sa", PASSWORD));
    // The app talks plaintext to the proxy, as the rewritten connection string says.
    config.encryption(EncryptionLevel::NotSupported);
    let tcp = TcpStream::connect(config.get_addr()).await.unwrap();
    Client::connect(config, tcp.compat_write()).await.unwrap()
}

async fn start_server() -> Container {
    let name = format!("reproit-mssql-live-{}", std::process::id());
    let env = ["--name", &name, "-e", "ACCEPT_EULA=Y", "-e"];
    let password = format!("MSSQL_SA_PASSWORD={PASSWORD}");
    let container = Container::run(1433, &[&env[..], &[&password, IMAGE]].concat());
    for _ in 0..240 {
        let tcp = TcpStream::connect(&container.addr).await;
        if let Ok(tcp) = tcp {
            let (host, port) = container.addr.rsplit_once(':').unwrap();
            let mut config = Config::new();
            config.host(host);
            config.port(port.parse().unwrap());
            config.authentication(AuthMethod::sql_server("sa", PASSWORD));
            config.encryption(EncryptionLevel::NotSupported);
            if Client::connect(config, tcp.compat_write()).await.is_ok() {
                return container;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{IMAGE} did not start");
}

fn rows(found: &[tiberius::Row]) -> Rows {
    found
        .iter()
        .map(|r| (r.get::<i32, _>(0).unwrap(), r.get::<&str, _>(1).map(str::to_owned)))
        .collect()
}

/// The same app work in record and replay: a tagged batch, a tagged parameterized query, and a
/// tagged insert.
async fn workload(addr: &str) -> (Rows, Rows, u64) {
    let mut client = connect(addr).await;
    let sql = "/*reproit:op1*/ SELECT id, name FROM t ORDER BY id";
    let text = rows(&client.simple_query(sql).await.unwrap().into_first_result().await.unwrap());
    let sql = "/*reproit:op2*/ SELECT id, name FROM t WHERE id > @P1 OR name IS NULL ORDER BY id";
    let found = client.query(sql, &[&2i32]).await.unwrap().into_first_result().await.unwrap();
    let sql = "/*reproit:op3*/ INSERT INTO t (id, name) VALUES (@P1, @P2)";
    let inserted = client.execute(sql, &[&9i32, &"zed"]).await.unwrap().total();
    (text, rows(&found), inserted)
}

#[tokio::test]
async fn mssql_record_replay_and_upstream_tls() {
    if !available() {
        return;
    }
    let container = start_server().await;
    let server = container.addr.clone();
    let mut admin = connect(&server).await;
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, name NVARCHAR(20))",
        "INSERT INTO t VALUES (1, N'a'), (2, NULL), (3, N'c')",
    ] {
        admin.simple_query(sql).await.unwrap().into_results().await.unwrap();
    }

    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: server.clone(), tls: None };
    let (addr, stats) = start(MssqlProxy { mode }, &hub).await;
    let recorded = workload(&addr.to_string()).await;
    let want: Rows = vec![(1, Some("a".into())), (2, None), (3, Some("c".into()))];
    assert_eq!(recorded, (want.clone(), want[1..].to_vec(), 1));
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.fail_open), (1, 0));

    // The server ran the statements without the tags.
    let tagged = "SELECT COUNT(*) FROM sys.dm_exec_query_stats s \
        CROSS APPLY sys.dm_exec_sql_text(s.sql_handle) x WHERE x.text LIKE '%' + CHAR(47) + '*reproit:%'";
    let count = admin.simple_query(tagged).await.unwrap().into_row().await.unwrap().unwrap();
    assert_eq!(count.get::<i32, _>(0), Some(0), "the server saw a tag");
    let effects = hub.effects();
    let json = serde_json::to_string(&effects.iter().map(|e| &e.1).collect::<Vec<_>>()).unwrap();
    assert!(!json.contains(PASSWORD) && !json.contains("\"sa\""), "credentials in the capture");
    let op = |id: &str| Attribution::Op(id.to_owned().try_into().unwrap());
    let find = |kind: MssqlKind, word: &str| {
        let found = effects.iter().find(|(_, e, _)| {
            matches!(&e.call, Call::Mssql { kind: k, sql, .. } if *k == kind && sql.contains(word))
        });
        found.map_or_else(|| panic!("{word}"), |(a, _, support)| (a.clone(), *support))
    };
    assert_eq!(find(MssqlKind::Batch, "ORDER BY id"), (op("op1"), false));
    assert_eq!(find(MssqlKind::Executesql, "id > @P1"), (op("op2"), false));
    assert_eq!(find(MssqlKind::Executesql, "INSERT"), (op("op3"), false));
    assert!(find(MssqlKind::Login, "").1, "the login is support");

    // Replay with no server at all, then a divergence.
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay_hub).await;
    assert_eq!(workload(&addr.to_string()).await, recorded);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 0));
    let mut client = connect(&addr.to_string()).await;
    let err = client.simple_query("SELECT 42").await.err().map(|e| e.to_string());
    assert!(err.unwrap_or_default().contains("reproit replay diverged"));
    assert_eq!(stats.snapshot().divergent_replies, 1);

    // Upstream TLS: the app talks plaintext to the proxy and the server sees a TLS session.
    // The container has a self-signed certificate, as `TrustServerCertificate=True` expects.
    let tls = Arc::new(UpstreamTls::trust_any("127.0.0.1").unwrap());
    let mode = Mode::Record { upstream: server.clone(), tls: Some(tls) };
    let (addr, stats) = start(MssqlProxy { mode }, &Arc::new(FakeHub::default())).await;
    let mut client = connect(&addr.to_string()).await;
    let sql = "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID";
    let row = client.simple_query(sql).await.unwrap().into_row().await.unwrap().unwrap();
    assert_eq!(row.get::<&str, _>(0), Some("TRUE"), "the server session uses TLS");
    assert_eq!(stats.snapshot().fail_open, 0);
    eprintln!("RAN mssql_live against {IMAGE}");
}
