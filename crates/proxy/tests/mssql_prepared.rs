//! `PreparedStatement.executeBatch` of mssql-jdbc: the first item runs `sp_executesql`, the second
//! `sp_prepexec`, and the next ones `sp_execute` with the handle. Later a batch of
//! `sp_unprepare` frees the handles.

mod common;
mod mssql_wire;

use std::sync::Arc;

use common::{FakeHub, start};
use mssql_wire::*;
use reproit_proxy::mssql_codec::{RPC, SQL_BATCH};
use reproit_proxy::mssql_tokens::{DONE_ERROR, done, error};
use reproit_proxy::{Attribution, Mode, MssqlProxy};
use reproit_record::Call;

const SQL: &str = "INSERT INTO bt (id) VALUES (@P0)";
const DECLARED: &str = "@P0 int";
/// The handle that the fake server gives.
const SERVER_HANDLE: i32 = 41;
/// The item that fails with a duplicate key.
const DUPLICATE: i32 = 9;

fn rpc(procedure: u8, params: &[Vec<u8>]) -> Vec<u8> {
    [all_headers(0), vec![0xFF, 0xFF, procedure, 0, 0, 0], params.concat()].concat()
}

fn int(flags: u8, value: &[u8]) -> Vec<u8> {
    param("", flags, &[0x26, 4], value)
}

fn text(value: &str) -> Vec<u8> {
    param("", 0, &NVARCHAR_INFO, &nvarchar(value))
}

fn executesql(item: i32) -> Vec<u8> {
    let sql = format!("/*reproit:opa*/ {SQL}");
    rpc(10, &[text(&sql), text(DECLARED), int(0, &int4(item))])
}

fn prepexec(item: i32) -> Vec<u8> {
    let sql = format!("/*reproit:opa*/ {SQL}");
    rpc(13, &[int(1, &[0]), text(DECLARED), text(&sql), int(0, &int4(item))])
}

fn execute(handle: i32, item: i32) -> Vec<u8> {
    rpc(12, &[int(0, &int4(handle)), int(0, &int4(item))])
}

/// A token of the kind of `DONE`: `DONEINPROC` (0xFF) or `DONEPROC` (0xFE).
fn done_as(kind: u8, status: u16) -> Vec<u8> {
    let mut token = done(status, 0x00C3, 1);
    token[0] = kind;
    token
}

/// The reply of a server to an RPC, with the handle for `sp_prepexec`.
fn rpc_reply(handle: Option<i32>, failed: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if failed {
        out.extend(error(2627, "duplicate key"));
    }
    out.extend(done_as(0xFF, if failed { DONE_ERROR } else { 0x11 }));
    out.extend([0x79, 0, 0, 0, 0]);
    if let Some(handle) = handle {
        out.extend([0xAC, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x26, 4, 4]);
        out.extend(handle.to_le_bytes());
    }
    out.extend(done_as(0xFE, 0));
    out
}

fn server_reply(kind: u8, payload: &[u8]) -> Vec<u8> {
    if kind == SQL_BATCH {
        return done_reply();
    }
    let handle = (payload[24] == 13).then_some(SERVER_HANDLE);
    let failed = payload.ends_with(&DUPLICATE.to_le_bytes());
    rpc_reply(handle, failed)
}

/// The handle in the reply to a `sp_prepexec`.
fn handle_of(reply: &[u8]) -> i32 {
    let at = reply.len() - 13 - 4;
    i32::from_le_bytes(reply[at..at + 4].try_into().unwrap())
}

async fn ask(client: &mut Client, payload: &[u8]) -> Vec<u8> {
    client.send(RPC, payload).await;
    client.next().await.unwrap()
}

#[tokio::test]
async fn a_jdbc_batch_is_recorded_in_its_op_and_replays() {
    let (addr, seen, _) = fake_server(server_reply).await;
    let hub = Arc::new(FakeHub::default());
    let (proxy, stats) =
        start(MssqlProxy { mode: Mode::Record { upstream: addr, tls: None } }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    ask(&mut client, &executesql(1)).await;
    let prepared = ask(&mut client, &prepexec(2)).await;
    assert_eq!(prepared, rpc_reply(Some(SERVER_HANDLE), false), "the app gets the handle");
    ask(&mut client, &execute(SERVER_HANDLE, 3)).await;
    ask(&mut client, &execute(SERVER_HANDLE, DUPLICATE)).await;
    client.send(SQL_BATCH, &batch_payload("EXEC sp_unprepare 41")).await;
    client.next().await.unwrap();
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(stats.snapshot().fail_open, 0);
    for (_, payload) in seen.lock().unwrap().iter() {
        assert!(!payload.windows(14).any(|w| w == utf16("reproit")), "the server sees no tag");
    }

    // Every item is a call of the op, in the form of `sp_executesql`, with its own value.
    let op = Attribution::Op("opa".to_owned().try_into().unwrap());
    let effects: Vec<_> =
        hub.effects().into_iter().filter(|(at, _, support)| !support && *at == op).collect();
    let sql: Vec<&str> = effects
        .iter()
        .map(|(_, effect, _)| match &effect.call {
            Call::Mssql { sql, .. } => sql.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(sql, [SQL; 4]);

    let replay = FakeHub::replaying_op(&hub, &op);
    let (proxy, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    assert_eq!(ask(&mut client, &executesql(1)).await, rpc_reply(None, false));
    // Replay gives its own handle.
    let prepared = ask(&mut client, &prepexec(2)).await;
    let handle = handle_of(&prepared);
    assert_eq!(prepared, rpc_reply(Some(handle), false));
    assert_eq!(ask(&mut client, &execute(handle, 3)).await, rpc_reply(None, false));
    assert_eq!(ask(&mut client, &execute(handle, DUPLICATE)).await, rpc_reply(None, true));
    client.send(SQL_BATCH, &batch_payload("EXEC sp_unprepare 1")).await;
    client.next().await.unwrap();
    assert_eq!(stats.snapshot().divergent_replies, 0);

    // A process that holds the statement from before runs the whole batch through its handle,
    // and one that does not runs `sp_executesql` for the same calls.
    let handle = handle_of(&ask(&mut client, &prepexec(1)).await);
    for item in [2, 3] {
        assert_eq!(ask(&mut client, &execute(handle, item)).await, rpc_reply(None, false));
    }
    assert_eq!(ask(&mut client, &executesql(3)).await, rpc_reply(None, false));
    assert_eq!(stats.snapshot().divergent_replies, 0);

    // A changed value diverges.
    ask(&mut client, &execute(handle, 4)).await;
    assert_eq!(stats.snapshot().divergent_replies, 1);
}
