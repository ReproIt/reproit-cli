//! What the MySQL proxy does with SQL that a driver repeats for each op, against a real MySQL 8.4
//! in Docker: tagged prepared statements must not use up the statements of the server, and a
//! transaction that the driver opens and ends itself must stay with its op.
// The server runs in a Linux Docker container, which the Windows job does not run.
#![cfg(not(windows))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Container, FakeHub, docker_available, start};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, TxOpts};
use reproit_proxy::{Attribution, Mode, MysqlProxy};
use reproit_record::{Call, OpId};

const IMAGE: &str = "mysql:8.4";

/// A connection that, as mysql2 does, keeps far more statements than the server allows.
async fn connect(addr: &str) -> mysql_async::Result<Conn> {
    let url = format!("mysql://root:pw@{addr}/shop?prefer_socket=false");
    let opts = OptsBuilder::from_opts(Opts::from_url(&url).unwrap()).stmt_cache_size(16_000);
    Conn::new(opts).await
}

async fn start_mysql() -> Container {
    let env = ["-e", "MYSQL_ROOT_PASSWORD=pw", "-e", "MYSQL_DATABASE=shop", IMAGE];
    let container = Container::run(3306, &env);
    for _ in 0..180 {
        if let Ok(conn) = connect(&container.addr).await {
            conn.disconnect().await.unwrap();
            return container;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{IMAGE} did not start");
}

fn op(id: &str) -> OpId {
    id.to_owned().try_into().unwrap()
}

async fn record(server: &Container, hub: &Arc<FakeHub>) -> Conn {
    let mode = Mode::Record { upstream: server.addr.clone(), tls: None };
    let (addr, _) = start(MysqlProxy { mode }, hub).await;
    connect(&addr.to_string()).await.unwrap()
}

#[tokio::test]
async fn tagged_statements_of_ended_ops_leave_the_server() {
    if !docker_available("mysql_statements") {
        return;
    }
    let server = start_mysql().await;
    let mut admin = connect(&server.addr).await.unwrap();
    admin.query_drop("SET GLOBAL max_prepared_stmt_count = 100").await.unwrap();
    let hub = Arc::new(FakeHub::default());
    hub.open.lock().unwrap().insert(op("slow"));
    let mut conn = record(&server, &hub).await;

    // `slow` is in flight all the time and runs its statement again at the end. `none` has no
    // tag, so the app can hold it for as long as it likes.
    let slow = "/*reproit:slow*/ SELECT ? + 1";
    let none = "SELECT ? + 1";
    for sql in [slow, none] {
        assert_eq!(conn.exec_first::<i64, _, _>(sql, (1,)).await.unwrap(), Some(2));
    }
    for i in 0..400i64 {
        let sql = format!("/*reproit:op{i}*/ SELECT ? + 1");
        let got: Option<i64> = conn.exec_first(sql, (i,)).await.unwrap_or_else(|err| {
            panic!("request {i} failed: {err}");
        });
        assert_eq!(got, Some(i + 1));
    }
    for sql in [slow, none] {
        assert_eq!(conn.exec_first::<i64, _, _>(sql, (1,)).await.unwrap(), Some(2));
    }
    // The prepare and the execute.
    let calls = hub.effects().into_iter().filter(|(at, ..)| *at == Attribution::Op(op("op399")));
    assert_eq!(calls.count(), 2, "the calls keep their ops");
}

#[tokio::test]
async fn a_transaction_of_the_driver_stays_with_its_op() {
    if !docker_available("mysql_statements") {
        return;
    }
    let server = start_mysql().await;
    let hub = Arc::new(FakeHub::default());
    let mut conn = record(&server, &hub).await;
    conn.query_drop("/*reproit:setup*/ CREATE TABLE t (id INT PRIMARY KEY)").await.unwrap();
    for (id, commit) in [(1, true), (2, false)] {
        let mut tx = conn.start_transaction(TxOpts::default()).await.unwrap();
        tx.query_drop(format!("/*reproit:op{id}*/ INSERT INTO t VALUES ({id})")).await.unwrap();
        tx.query_drop("SAVEPOINT s").await.unwrap();
        if commit { tx.commit().await.unwrap() } else { tx.rollback().await.unwrap() }
    }
    let rows: Vec<i32> = conn.query("/*reproit:check*/ SELECT id FROM t").await.unwrap();
    assert_eq!(rows, [1]);

    let effects = hub.effects();
    let of = |wanted: &str| -> Vec<(Attribution, bool)> {
        let same = |call: &Call| matches!(call, Call::Mysql { sql, .. } if sql == wanted);
        let found = effects.iter().filter(|(_, effect, _)| same(&effect.call));
        found.map(|(at, _, support)| (at.clone(), *support)).collect()
    };
    // An untagged call that is not support makes all ops in flight ambiguous.
    assert_eq!(of("START TRANSACTION"), vec![(Attribution::Dropped, true); 2]);
    assert_eq!(of("ROLLBACK"), [(Attribution::Dropped, true)]);
    assert_eq!(of("COMMIT"), [(Attribution::Op(op("op1")), false)]);
    let savepoints = ["op1", "op2"].map(|id| (Attribution::Op(op(id)), false));
    assert_eq!(of("SAVEPOINT s"), savepoints);
}

/// A server can send an `ERR` that answers no command before it closes: at `wait_timeout`, or
/// when a client drops its socket without `COM_QUIT`. The connection carried no unrecorded
/// call, so recording must not count a failure.
#[tokio::test]
async fn an_unasked_error_of_the_server_is_no_lost_call() {
    if !docker_available("mysql_statements") {
        return;
    }
    let server = start_mysql().await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: server.addr.clone(), tls: None };
    let (addr, stats) = start(MysqlProxy { mode }, &hub).await;
    let mut conn = connect(&addr.to_string()).await.unwrap();
    conn.query_drop("SET SESSION wait_timeout = 1").await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(conn.query_drop("SELECT 1").await.is_err(), "the server closed the connection");
    assert_eq!(stats.snapshot().fail_open, 0);
    assert_eq!(hub.lost.load(std::sync::atomic::Ordering::SeqCst), 0);
}
