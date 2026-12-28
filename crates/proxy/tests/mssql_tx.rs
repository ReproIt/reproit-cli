//! Transactions of concurrent ops on the SQL Server proxy. `SqlClient` sends begin, commit, and
//! rollback as Transaction Manager requests with no tag, and other clients send SQL batches.

mod common;
mod mssql_wire;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::{FakeHub, TwoOps, start};
use mssql_wire::*;
use reproit_proxy::mssql_codec::{RESET_CONNECTION, RPC, SQL_BATCH, TRANSACTION_MANAGER};
use reproit_proxy::{Attribution, Mode, MssqlProxy};
use reproit_record::Call;

/// A request of a client: the TDS packet type and the payload.
type Request = (u8, Vec<u8>);

/// How a client begins and ends a transaction, and the SQL that the calls hold.
type Shape = (fn() -> Request, fn() -> Request, [&'static str; 2]);

/// The requests after `begin` and a statement of `opa`, with their status bits, then how many
/// calls the capture of `opa` lists and how many calls are ambiguous.
type Uncertain = (&'static str, Vec<(Request, u8)>, usize, u32);

fn tm(verb: u16, name: &str) -> Request {
    (TRANSACTION_MANAGER, tm_payload(verb, name))
}

fn begin() -> Request {
    tm(5, "")
}

fn commit() -> Request {
    tm(7, "")
}

fn rollback() -> Request {
    tm(8, "")
}

fn batch(sql: &str) -> Request {
    (SQL_BATCH, batch_payload(sql))
}

fn statement(op: &str) -> Request {
    let sql = format!("/*reproit:{op}*/ SELECT @p0");
    (RPC, sp_executesql(&sql, "@p0 int", &[param("@p0", 0, &[0x26, 4], &int4(5))]))
}

/// A proxy with a fake server of its own that records into `hub`, and a client that logged in.
async fn connection(hub: &Arc<TwoOps>) -> Client {
    let (addr, _, _) = fake_server(|_, _| done_reply()).await;
    let mode = Mode::Record { upstream: addr, tls: None };
    let (proxy, _) = start(MssqlProxy { mode }, hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    client
}

async fn run(client: &mut Client, (kind, payload): Request, bits: u8) {
    client.send_with(kind, &payload, bits).await;
    client.next().await.unwrap();
}

/// What the capture of `op` lists, and what every capture holds (without the logins).
fn calls(hub: &TwoOps, op: &str) -> (Vec<String>, Vec<String>) {
    let (mut own, mut support) = (Vec::new(), Vec::new());
    let op = Attribution::Op(op.to_owned().try_into().unwrap());
    for (attribution, effect, is_support) in hub.hub.effects() {
        let Call::Mssql { sql, .. } = effect.call else { panic!("not a SQL Server call") };
        if is_support && !sql.is_empty() {
            support.push(sql);
        } else if attribution == op {
            own.push(sql);
        }
    }
    (own, support)
}

/// Replays `requests` with the capture of `op`. Every reply is the recorded one.
async fn replays(hub: &TwoOps, op: &str, requests: Vec<Request>) {
    let op = Attribution::Op(op.to_owned().try_into().unwrap());
    let replay_hub = FakeHub::replaying_op(&hub.hub, &op);
    let (proxy, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay_hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    for (kind, payload) in requests {
        client.send(kind, &payload).await;
        assert_eq!(client.next().await.unwrap(), done_reply());
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

#[tokio::test]
async fn untagged_commits_of_two_ops_go_to_the_owner_of_each_transaction() {
    let shapes: [Shape; 2] = [
        (begin, commit, ["begin", "commit"]),
        (|| batch("BEGIN TRAN"), || batch("COMMIT TRAN;"), ["BEGIN TRAN", "COMMIT TRAN;"]),
    ];
    for (open, close, [opened, closed]) in shapes {
        let hub = Arc::new(TwoOps::default());
        let (mut a, mut b) = (connection(&hub).await, connection(&hub).await);
        run(&mut a, open(), 0).await;
        run(&mut b, open(), 0).await;
        run(&mut a, statement("opa"), 0).await;
        run(&mut b, statement("opb"), 0).await;
        run(&mut b, close(), 0).await;
        run(&mut a, close(), 0).await;
        assert_eq!(hub.hub.settled_open_calls().await, 0);
        assert_eq!(hub.ambiguous.load(Ordering::SeqCst), 0);
        for op in ["opa", "opb"] {
            let (own, support) = calls(&hub, op);
            assert_eq!(own, ["SELECT @p0", closed], "{op}");
            assert_eq!(support, [opened, opened]);
            replays(&hub, op, vec![open(), statement(op), close()]).await;
        }
    }
}

#[tokio::test]
async fn a_pooled_connection_gives_nothing_to_the_op_before() {
    let hub = Arc::new(TwoOps::default());
    let mut client = connection(&hub).await;
    for request in [begin(), statement("opa"), commit()] {
        run(&mut client, request, 0).await;
    }
    // The pool resets the connection on the first request of the next op.
    run(&mut client, begin(), RESET_CONNECTION).await;
    let savepoint = tm(9, "__EFSavePoint");
    for request in [savepoint, statement("opb"), rollback()] {
        run(&mut client, request, 0).await;
    }
    assert_eq!(hub.ambiguous.load(Ordering::SeqCst), 0);
    assert_eq!(calls(&hub, "opa").0, ["SELECT @p0", "commit"]);
    let (own, support) = calls(&hub, "opb");
    assert_eq!(own, ["SELECT @p0"]);
    assert_eq!(support, ["begin", "begin", "save __EFSavePoint", "rollback"]);
    let shape = vec![begin(), tm(9, "__EFSavePoint"), statement("opb"), rollback()];
    replays(&hub, "opb", shape).await;
    assert_eq!(hub.hub.settled_open_calls().await, 0);
}

#[tokio::test]
async fn a_statement_with_no_certain_owner_stays_ambiguous() {
    let cases: [Uncertain; 6] = [
        ("lone statement", vec![(batch("UPDATE t SET a = 1"), 0)], 1, 1),
        ("commit after the end", vec![(commit(), 0), (commit(), 0)], 2, 1),
        ("reset bit", vec![(batch("SELECT 2"), RESET_CONNECTION), (commit(), 0)], 1, 2),
        ("reset procedure", vec![(reset_procedure(), 0), (commit(), 0)], 1, 2),
        ("nested begin", vec![(batch("BEGIN TRAN"), 0), (commit(), 0)], 1, 1),
        ("named begin", vec![(tm(5, "user-7"), 0)], 1, 1),
    ];
    for (case, requests, owned, ambiguous) in cases {
        let hub = Arc::new(TwoOps::default());
        let mut client = connection(&hub).await;
        for request in [begin(), statement("opa")] {
            run(&mut client, request, 0).await;
        }
        for (request, bits) in requests {
            run(&mut client, request, bits).await;
        }
        let (own, support) = calls(&hub, "opa");
        assert_eq!(own.len(), owned, "{case}: {own:?}");
        assert!(!support.iter().any(|sql| sql.contains("user-7")), "{case}");
        assert_eq!(hub.ambiguous.load(Ordering::SeqCst), ambiguous, "{case}");
    }
}

/// `sp_reset_connection` as an RPC, which some clients send in place of the reset bit.
fn reset_procedure() -> Request {
    let name = "sp_reset_connection";
    let mut payload = all_headers(0);
    payload.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
    payload.extend(utf16(name));
    payload.extend([0, 0]);
    (RPC, payload)
}

/// mssql-jdbc checks an idle pooled connection (`Connection.isValid`, which `HikariCP` calls) with
/// an untagged `SELECT 1`. It is no call of an op. Any other untagged query stays ambiguous.
#[tokio::test]
async fn the_ping_of_a_jdbc_pool_is_support() {
    let hub = Arc::new(TwoOps::default());
    let mut client = connection(&hub).await;
    run(&mut client, batch("SELECT 1"), 0).await;
    assert_eq!(hub.ambiguous.load(Ordering::SeqCst), 0);
    assert_eq!(calls(&hub, "opa"), (vec![], vec!["SELECT 1".to_owned()]));
    for sql in ["SELECT 2", "SELECT 1 FROM users", "SELECT 1; SELECT name FROM users"] {
        run(&mut client, batch(sql), 0).await;
    }
    assert_eq!(hub.ambiguous.load(Ordering::SeqCst), 3);
    // With a tag it is a query of that request.
    run(&mut client, batch("/*reproit:opa*/ SELECT 1"), 0).await;
    assert_eq!(calls(&hub, "opa").0, ["SELECT 1"]);
}

/// mssql-jdbc ends a transaction with its own guarded batch, and `HikariCP` turns autocommit
/// back on when a connection returns to the pool. Neither has a tag.
#[tokio::test]
async fn the_transaction_batches_of_mssql_jdbc_stay_with_their_op() {
    let commit = || batch("IF @@TRANCOUNT > 0 COMMIT TRAN");
    let rollback = || batch("IF @@TRANCOUNT > 0 ROLLBACK TRAN");
    let reset = || batch("set implicit_transactions off IF @@TRANCOUNT > 0 COMMIT TRAN ");
    let start = || batch("set implicit_transactions on ");
    let hub = Arc::new(TwoOps::default());
    let (mut a, mut b) = (connection(&hub).await, connection(&hub).await);
    for request in [start(), statement("opa"), commit(), reset()] {
        run(&mut a, request, 0).await;
    }
    for request in [start(), statement("opb"), rollback(), reset()] {
        run(&mut b, request, 0).await;
    }
    assert_eq!(hub.ambiguous.load(Ordering::SeqCst), 0);
    assert_eq!(calls(&hub, "opa").0, ["SELECT @p0", "IF @@TRANCOUNT > 0 COMMIT TRAN"]);
    assert_eq!(calls(&hub, "opb").0, ["SELECT @p0"]);
    // The same batches with a tag are calls of that request.
    let tagged = |sql: &str| batch(&format!("/*reproit:opc*/ {sql}"));
    let mut c = connection(&hub).await;
    for sql in ["IF @@TRANCOUNT > 0 ROLLBACK TRAN", "IF @@TRANCOUNT > 0 COMMIT TRAN"] {
        run(&mut c, tagged(sql), 0).await;
    }
    assert_eq!(calls(&hub, "opc").0.len(), 2);
}
