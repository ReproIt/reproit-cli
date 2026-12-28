//! The SQL Server proxy against a real SQL Server 2022 in Docker, driven by a real TDS client
//! (`tiberius`): record a tagged batch, a parameterized query (`sp_executesql`), and an insert,
//! check that the server never sees the tags or the credentials in the capture, replay with no
//! upstream socket, diverge on an unrecorded query, and record over upstream TLS. Without
//! Docker, or on a CPU that cannot run the image, it skips (see `available`).
// The server runs in a Linux Docker container, which the Windows job does not run.
#![cfg(not(windows))]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{Container, FakeHub, TwoOps, docker_available, start};
use reproit_proxy::{Attribution, Mode, MssqlProxy, Replayed, UpstreamTls};
use reproit_record::{Answer, Call, MssqlKind, Protocol};
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel};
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
    // Tests of one process run at the same time, so the name needs more than the PID.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let name = format!("reproit-mssql-live-{}-{n}", std::process::id());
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

/// An `--answer` with a GUID, two decimals, a `datetime2`, and a `date` reaches a real TDS client with the
/// right values, for a batch and for a parameterized query (an RPC), NULLs included.
#[tokio::test]
async fn mssql_answers_with_guid_decimal_and_datetime2_reach_the_client() {
    if !available() {
        return;
    }
    let container = start_server().await;
    // Record a login and one query of each kind, so that replay has the support calls.
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: container.addr.clone(), tls: None };
    let (addr, _) = start(MssqlProxy { mode }, &hub).await;
    let mut client = connect(&addr.to_string()).await;
    client.simple_query("SELECT 1").await.unwrap().into_results().await.unwrap();
    client.query("SELECT @P1", &[&1i32]).await.unwrap().into_results().await.unwrap();
    drop(client);

    let answer = Answer::parse(
        Protocol::Mssql,
        &serde_json::json!({
            "columns": ["g", "d", "n", "t", "day"],
            "types": ["uniqueidentifier", "decimal(18,2)", "numeric", "datetime2", "date"],
            "rows": [
                ["3F2504E0-4f89-11d3-9a0c-0305e82c3301", "-12.50", "123456789012345678901234567890.12345", "2024-05-01T12:34:56.1234567", "2024-05-01"],
                [null, null, null, null, null]
            ],
        }),
    )
    .unwrap();
    let replay = FakeHub::replaying(&hub);
    for (_, effect, _) in hub.effects() {
        if matches!(&effect.call, Call::Mssql { kind, .. } if *kind != MssqlKind::Login) {
            replay.answer(&effect.call, Replayed::Answer(answer.clone()));
        }
    }
    let (addr, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay).await;
    let mut client = connect(&addr.to_string()).await;
    let batch = client.simple_query("SELECT 1").await.unwrap();
    let mut found = vec![batch.into_first_result().await.unwrap()];
    let rpc = client.query("SELECT @P1", &[&1i32]).await.unwrap();
    found.push(rpc.into_first_result().await.unwrap());
    for rows in found {
        assert_eq!(rows.len(), 2);
        let mut rows = rows.into_iter();
        let cells: Vec<ColumnData> = rows.next().unwrap().into_iter().collect();
        let [
            ColumnData::Guid(g),
            ColumnData::Numeric(d),
            ColumnData::Numeric(n),
            ColumnData::DateTime2(t),
            ColumnData::Date(day),
        ] = &cells[..]
        else {
            panic!("{cells:?}")
        };
        assert_eq!(g.unwrap().to_string(), "3f2504e0-4f89-11d3-9a0c-0305e82c3301");
        let d = d.unwrap();
        assert_eq!((d.value(), d.scale()), (-1250, 2));
        let n = n.unwrap();
        assert_eq!((n.value(), n.scale()), (12_345_678_901_234_567_890_123_456_789_012_345, 5));
        let t = t.unwrap();
        assert_eq!(t.date().days(), 739_006);
        assert_eq!((t.time().increments(), t.time().scale()), (452_961_234_567, 7));
        assert_eq!(day.unwrap().days(), 739_006);
        let nulls: Vec<ColumnData> = rows.next().unwrap().into_iter().collect();
        assert!(matches!(
            &nulls[..],
            [
                ColumnData::Guid(None),
                ColumnData::Numeric(None),
                ColumnData::Numeric(None),
                ColumnData::DateTime2(None),
                ColumnData::Date(None)
            ]
        ));
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);
    eprintln!("RAN mssql_live answers against {IMAGE}");
}

/// Runs a statement and reads its whole reply.
async fn run(client: &mut Client<Compat<TcpStream>>, sql: &str) {
    client.simple_query(sql).await.unwrap().into_results().await.unwrap();
}

/// The work of one op in a transaction: an untagged begin, a tagged insert, an untagged commit.
async fn insert_in_transaction(addr: &str, id: i32) {
    let mut client = connect(addr).await;
    run(&mut client, "BEGIN TRAN").await;
    let sql = format!("/*reproit:op{id}*/ INSERT INTO t (id) VALUES (@P1)");
    assert_eq!(client.execute(sql, &[&id]).await.unwrap().total(), 1);
    run(&mut client, "COMMIT").await;
}

/// Two ops with a transaction each, interleaved on two connections: each capture gets its own
/// commit, nothing is ambiguous, and the capture replays.
#[tokio::test]
async fn mssql_concurrent_transactions_keep_their_commits() {
    if !available() {
        return;
    }
    let container = start_server().await;
    run(&mut connect(&container.addr).await, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    let hub = Arc::new(TwoOps::default());
    let mode = Mode::Record { upstream: container.addr.clone(), tls: None };
    let (addr, stats) = start(MssqlProxy { mode }, &hub).await;
    let addr = addr.to_string();
    let (mut a, mut b) = (connect(&addr).await, connect(&addr).await);
    run(&mut a, "BEGIN TRAN").await;
    run(&mut b, "BEGIN TRAN").await;
    for (client, id) in [(&mut a, 1i32), (&mut b, 2)] {
        let sql = format!("/*reproit:op{id}*/ INSERT INTO t (id) VALUES (@P1)");
        assert_eq!(client.execute(sql, &[&id]).await.unwrap().total(), 1);
    }
    run(&mut b, "COMMIT").await;
    run(&mut a, "COMMIT").await;
    assert_eq!((hub.ambiguous.load(Ordering::SeqCst), stats.snapshot().fail_open), (0, 0));
    for id in [1, 2] {
        let op = Attribution::Op(format!("op{id}").try_into().unwrap());
        let effects = hub.hub.effects();
        let own = effects.iter().filter(|(a, _, support)| *a == op && !support);
        let sql: Vec<&str> = own
            .map(|(_, e, _)| match &e.call {
                Call::Mssql { sql, .. } => sql.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(sql, ["INSERT INTO t (id) VALUES (@P1)", "COMMIT"], "op{id}");
        let replay_hub = FakeHub::replaying_op(&hub.hub, &op);
        let (addr, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay_hub).await;
        insert_in_transaction(&addr.to_string(), id).await;
        assert_eq!(stats.snapshot().divergent_replies, 0);
    }
    eprintln!("RAN mssql_live transactions against {IMAGE}");
}
