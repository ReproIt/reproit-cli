//! Postgres proxy over real sockets: record a P/B/D/E/S round trip through a scripted server,
//! replay the same bytes with no upstream, encode an `--answer`, and fail closed on divergence.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    FakeHub, exchange, pg_bind, pg_parse, pg_startup, pg_startup_message, scripted, start,
};
use reproit_proxy::{
    Attribution, Backend, Mode, PostgresProxy, Replayed, encode_msg, error_response,
};
use reproit_record::{Answer, Body, Call, PgStep, PgType, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const DIVERGED: &str = "reproit: replay diverged, see the reproit output";

/// A `RowDescription` of text columns in text format.
fn text_columns(names: &[&str]) -> Vec<u8> {
    let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    Backend::typed_row_description(&names, &[], &[])
}

fn auth(code: u32) -> Vec<u8> {
    encode_msg(b'R', &code.to_be_bytes())
}

fn session() -> Vec<u8> {
    [
        Backend::parameter_status("server_version", "16.4"),
        // Record stores zeros for the secret, so replay gives the same bytes.
        Backend::backend_key(42, 0),
        Backend::ready(b'I'),
    ]
    .concat()
}

/// Parse, Bind, Describe portal, Execute, Sync, with `sql` (which may carry a tag).
fn extended(sql: &str) -> Vec<u8> {
    [
        pg_parse("", sql),
        pg_bind("", &[Some("7")], &[]),
        encode_msg(b'D', b"P\0"),
        encode_msg(b'E', b"\0\0\0\0\0"),
        encode_msg(b'S', b""),
    ]
    .concat()
}

fn select_reply() -> Vec<u8> {
    [
        encode_msg(b'1', b""),
        encode_msg(b'2', b""),
        text_columns(&["n"]),
        Backend::data_row(&[Some("7".to_owned())]),
        Backend::command_complete("SELECT 1"),
        Backend::ready(b'I'),
    ]
    .concat()
}

/// What replay sends after a `StartupMessage` when no startup was recorded.
fn synthesized_session() -> Vec<u8> {
    let params = [
        ("server_version", "17.0"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("TimeZone", "UTC"),
    ];
    let mut out = auth(0);
    for (name, value) in params {
        out.extend(Backend::parameter_status(name, value));
    }
    out.extend(Backend::backend_key(1, 1));
    out.extend(Backend::ready(b'I'));
    out
}

/// A client of a replay proxy with no recorded startup: it gets the synthesized session.
async fn replay_client(addr: std::net::SocketAddr) -> TcpStream {
    let mut client = TcpStream::connect(addr).await.unwrap();
    let session = synthesized_session();
    assert_eq!(exchange(&mut client, &pg_startup_message(), &session).await, session);
    client
}

async fn connect_and_start(addr: std::net::SocketAddr, after_startup: &[u8]) -> TcpStream {
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &pg_startup(80_877_103, b""), b"N").await, b"N");
    assert_eq!(exchange(&mut client, &pg_startup_message(), after_startup).await, after_startup);
    client
}

#[tokio::test]
async fn record_then_replay_extended_round_trip() {
    let password = encode_msg(b'p', b"secret\0");
    let tagged = extended("/*reproit:op1*/ select $1::int");
    let (upstream, server) = scripted(vec![
        (pg_startup_message(), auth(3)),
        (password.clone(), [auth(0), session()].concat()),
        (extended("select $1::int"), select_reply()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;

    let mut client = connect_and_start(addr, &auth(3)).await;
    let wire = [auth(0), session()].concat();
    assert_eq!(exchange(&mut client, &password, &wire).await, wire);
    assert_eq!(exchange(&mut client, &tagged, &select_reply()).await, select_reply());
    client.write_all(&encode_msg(b'X', b"")).await.unwrap();
    drop(client);
    let got = server.await.unwrap();
    assert_eq!(got[2], extended("select $1::int"), "the tag is gone upstream");
    assert_eq!(got[3], encode_msg(b'X', b""));

    let effects = hub.effects();
    assert_eq!(effects.len(), 2);
    let (attribution, startup, support) = &effects[0];
    assert_eq!((attribution, *support), (&Attribution::Dropped, true));
    assert_eq!(startup.call, Call::Postgres { steps: vec![] });
    assert_eq!(startup.reply, Reply::Postgres { wire: Body::from_bytes(&session()) });
    let (attribution, trip, support) = &effects[1];
    assert_eq!(attribution, &Attribution::Op("op1".to_owned().try_into().unwrap()));
    assert!(!support);
    let step = |params: Vec<Option<Body>>, execute| PgStep {
        sql: "select $1::int".into(),
        params,
        execute,
    };
    let steps = vec![step(vec![], false), step(vec![Some(Body::Text("7".into()))], true)];
    assert_eq!(trip.call, Call::Postgres { steps });
    assert_eq!(trip.reply, Reply::Postgres { wire: Body::from_bytes(&select_reply()) });
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.fail_open), (1, 2, 0));

    // Replay serves the same bytes and opens no upstream socket.
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &replay_hub).await;
    let mut client = connect_and_start(addr, &[auth(0), session()].concat()).await;
    assert_eq!(exchange(&mut client, &tagged, &select_reply()).await, select_reply());
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 0, 2));
}

#[tokio::test]
async fn replay_encodes_answer_rows() {
    let hub = Arc::new(FakeHub::default());
    let rows = Answer::Rows {
        columns: vec!["id".into(), "price".into()],
        types: vec![PgType::Text; 2],
        rows: vec![vec![Some("1".into()), None]],
        command: "SELECT 1".into(),
    };
    let step = |execute| PgStep { sql: "select id, price from t".into(), params: vec![], execute };
    let extended_call = Call::Postgres { steps: vec![step(false), step(true)] };
    let simple_call = Call::Postgres { steps: vec![step(true)] };
    hub.answer(&extended_call, Replayed::Answer(rows.clone()));
    hub.answer(&simple_call, Replayed::Answer(rows));
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = replay_client(addr).await;

    let columns = text_columns(&["id", "price"]);
    let row = Backend::data_row(&[Some("1".to_owned()), None]);
    let done = Backend::command_complete("SELECT 1");
    let messages = [
        pg_parse("", "select id, price from t"),
        pg_bind("", &[], &[]),
        encode_msg(b'D', b"P\0"),
        encode_msg(b'E', b"\0\0\0\0\0"),
        encode_msg(b'S', b""),
    ]
    .concat();
    let want = [
        encode_msg(b'1', b""),
        encode_msg(b'2', b""),
        columns.clone(),
        row.clone(),
        done.clone(),
        Backend::ready(b'I'),
    ]
    .concat();
    assert_eq!(exchange(&mut client, &messages, &want).await, want);
    let query = encode_msg(b'Q', b"select id, price from t\0");
    let want = [columns, row, done, Backend::ready(b'I')].concat();
    assert_eq!(exchange(&mut client, &query, &want).await, want);
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// One `RowDescription` field: name, no table, the type OID and size, and the format.
fn field(name: &str, oid: u32, size: i16, format: u16) -> Vec<u8> {
    let mut out = format!("{name}\0").into_bytes();
    out.extend([0u8; 6]);
    out.extend(oid.to_be_bytes());
    out.extend(size.to_be_bytes());
    out.extend((-1i32).to_be_bytes());
    out.extend(format.to_be_bytes());
    out
}

type Cells = Vec<Vec<Option<Vec<u8>>>>;

/// Replays a typed answer to a simple Query (text cells) and to an extended round trip whose Bind
/// asks for binary results (binary cells), and checks the `RowDescription` fields.
async fn typed_round_trip(
    json: serde_json::Value,
    fields: &[(&str, u32, i16)],
    text: Cells,
    binary: Cells,
) {
    let hub = Arc::new(FakeHub::default());
    let answer = Answer::parse(reproit_record::Protocol::Postgres, &json).unwrap();
    let step = |execute| PgStep { sql: "select typed".into(), params: vec![], execute };
    hub.answer(&Call::Postgres { steps: vec![step(true)] }, Replayed::Answer(answer.clone()));
    hub.answer(&Call::Postgres { steps: vec![step(false), step(true)] }, Replayed::Answer(answer));
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = replay_client(addr).await;
    let description = |format: u16| {
        let mut body = u16::try_from(fields.len()).unwrap().to_be_bytes().to_vec();
        for (name, oid, size) in fields {
            body.extend(field(name, *oid, *size, format));
        }
        encode_msg(b'T', &body)
    };
    let done = Backend::command_complete(&format!("SELECT {}", text.len()));
    let mut want = vec![description(0)];
    want.extend(text.iter().map(|row| Backend::data_row(row)));
    want.extend([done.clone(), Backend::ready(b'I')]);
    let query = encode_msg(b'Q', b"select typed\0");
    assert_eq!(exchange(&mut client, &query, &want.concat()).await, want.concat());

    let messages = [
        pg_parse("", "select typed"),
        // One result format for all columns: binary.
        pg_bind("", &[], &[1]),
        encode_msg(b'D', b"P\0"),
        encode_msg(b'E', b"\0\0\0\0\0"),
        encode_msg(b'S', b""),
    ];
    let mut want = vec![encode_msg(b'1', b""), encode_msg(b'2', b""), description(1)];
    want.extend(binary.iter().map(|row| Backend::data_row(row)));
    want.extend([done, Backend::ready(b'I')]);
    assert_eq!(exchange(&mut client, &messages.concat(), &want.concat()).await, want.concat());
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

fn cells(row: &[Option<&[u8]>]) -> Vec<Option<Vec<u8>>> {
    row.iter().map(|cell| cell.map(<[u8]>::to_vec)).collect()
}

/// A typed answer from JSON: text values, and the binary form of each type, jsonb with its
/// version byte.
#[tokio::test]
async fn replay_encodes_typed_answers_in_text_and_binary() {
    let json = serde_json::json!({"columns": ["n", "big", "f", "ok", "j", "s"],
        "rows": [[7, 5_000_000_000_i64, 0.5, true, {"a": 1}, null]]});
    let fields = [
        ("n", 23, 4),
        ("big", 20, 8),
        ("f", 701, 8),
        ("ok", 16, 1),
        ("j", 3802, -1),
        ("s", 25, -1),
    ];
    let text = [Some(b"7".as_slice()), Some(b"5000000000"), Some(b"0.5"), Some(b"t")];
    let text = [text.as_slice(), &[Some(br#"{"a":1}"#), None]].concat();
    let (n, big, f) = (7i32.to_be_bytes(), 5_000_000_000_i64.to_be_bytes(), 0.5f64.to_be_bytes());
    let binary =
        [Some(n.as_slice()), Some(&big), Some(&f), Some(&[1]), Some(b"\x01{\"a\":1}"), None];
    typed_round_trip(json, &fields, vec![cells(&text)], vec![cells(&binary)]).await;
}

/// `numeric`, `timestamptz`, and `timestamp` answers: text as Postgres sends it in UTC, and binary
/// bytes equal to Postgres 17 `numeric_send`, `timestamptz_send`, and `timestamp_send`.
#[tokio::test]
async fn replay_encodes_numeric_and_timestamptz_in_text_and_binary() {
    let values = ["0", "12.50", "-0.0001", "123456789.123", "10000", "NaN", ".5", "007.10", "-3"];
    let at = "2026-01-05T10:00:00.25+02:00";
    let [tz, ts] = ["2026-01-05 08:00:00.25+00", "2026-01-05 08:00:00.25"];
    let rows: Vec<_> = values.iter().map(|v| serde_json::json!([v, at, ts])).collect();
    let json = serde_json::json!({"columns": ["n", "a", "b"],
        "types": ["numeric", "timestamptz", "timestamp"], "rows": rows});
    let row = |v: &&str| [v, tz, ts].map(|cell| Some(cell.as_bytes().to_vec())).to_vec();
    let text = values.iter().map(row).collect();
    let numeric_send = "0000000000000000 0002000000000002000c1388 0001ffff400000040001 \
        0004000200000003000109291a8504ce 00010001000000000001 00000000c0000000 \
        0001ffff000000011388 0002000000000002000703e8 00010000400000000003";
    let hex = |h: &str| -> Vec<u8> {
        (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
    };
    let at = Some(hex("0002ea9e36e6d090"));
    let row = |n| vec![Some(hex(n)), at.clone(), at.clone()];
    let binary = numeric_send.split_whitespace().map(row).collect();
    typed_round_trip(json, &[("n", 1700, -1), ("a", 1184, 8), ("b", 1114, 8)], text, binary).await;
}

#[tokio::test]
async fn replay_divergence_is_an_error_response() {
    let hub = Arc::new(FakeHub::default());
    let error = Answer::PgError { code: "23505".into(), message: "duplicate key".into() };
    let insert = Call::Postgres {
        steps: vec![PgStep {
            sql: "insert into t values (1)".into(),
            params: vec![],
            execute: true,
        }],
    };
    hub.answer(&insert, Replayed::Answer(error));
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = replay_client(addr).await;
    let want = [error_response("XX000", DIVERGED), Backend::ready(b'I')].concat();
    let query = encode_msg(b'Q', b"/*reproit:op1*/ select 1\0");
    assert_eq!(exchange(&mut client, &query, &want).await, want);
    let want = [error_response("23505", "duplicate key"), Backend::ready(b'I')].concat();
    let query = encode_msg(b'Q', b"insert into t values (1)\0");
    assert_eq!(exchange(&mut client, &query, &want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.divergent_replies, snap.upstream_connects), (1, 0));
}

/// Parse a named statement, Describe it, Flush: what asyncpg sends before it waits.
fn asyncpg_prepare(sql: &str) -> Vec<u8> {
    [pg_parse("s1", sql), encode_msg(b'D', b"Ss1\0"), encode_msg(b'H', b"")].concat()
}

fn prepare_reply() -> Vec<u8> {
    [encode_msg(b'1', b""), Backend::parameter_description(&[25]), text_columns(&["n"])].concat()
}

/// Bind the prepared statement with the text parameter "7", Execute, Sync.
fn asyncpg_execute() -> Vec<u8> {
    [pg_bind("s1", &[Some("7")], &[]), encode_msg(b'E', b"\0\0\0\0\0"), encode_msg(b'S', b"")]
        .concat()
}

fn execute_reply() -> Vec<u8> {
    [
        encode_msg(b'2', b""),
        Backend::data_row(&[Some("7".to_owned())]),
        Backend::command_complete("SELECT 1"),
        Backend::ready(b'I'),
    ]
    .concat()
}

#[tokio::test]
async fn flushed_prepare_records_and_replays_before_sync() {
    // asyncpg sends Parse, Describe, Flush, waits for the description, and only then sends Bind,
    // Execute, Sync. So replay answers at the Flush, or SQLAlchemy asyncpg apps hang.
    // The Bind has no SQL, so it takes the op tag of its statement's Parse.
    let tagged = asyncpg_prepare("/*reproit:op1*/ select $1::int");
    let (upstream, server) = scripted(vec![
        (pg_startup_message(), [auth(0), session()].concat()),
        (asyncpg_prepare("select $1::int"), prepare_reply()),
        (asyncpg_execute(), execute_reply()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = connect_and_start(addr, &[auth(0), session()].concat()).await;
    assert_eq!(exchange(&mut client, &tagged, &prepare_reply()).await, prepare_reply());
    assert_eq!(exchange(&mut client, &asyncpg_execute(), &execute_reply()).await, execute_reply());
    drop(client);
    server.await.unwrap();
    let effects = hub.effects();
    assert_eq!(effects.len(), 3, "startup, prepare, execute");
    assert!(effects[1].2);
    assert_eq!(effects[1].1.reply, Reply::Postgres { wire: Body::from_bytes(&prepare_reply()) });
    let (attribution, execute, support) = &effects[2];
    assert_eq!(attribution, &Attribution::Op("op1".to_owned().try_into().unwrap()));
    assert!(!support);
    let step = PgStep {
        sql: "select $1::int".into(),
        params: vec![Some(Body::Text("7".into()))],
        execute: true,
    };
    assert_eq!(execute.call, Call::Postgres { steps: vec![step] });

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &replay_hub).await;
    let mut client = connect_and_start(addr, &[auth(0), session()].concat()).await;
    let reply = prepare_reply();
    let described = exchange(&mut client, &tagged, &reply);
    let described = tokio::time::timeout(Duration::from_secs(5), described).await;
    assert_eq!(described.expect("replay answers before Sync"), prepare_reply());
    assert_eq!(exchange(&mut client, &asyncpg_execute(), &execute_reply()).await, execute_reply());
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 0));
}

/// A cursor (node-postgres `rows`, pg-cursor) sends Execute with a row limit and Flush, waits
/// for the rows, and sends Sync only at the end. Record relays the server's answer, and replay
/// answers at the Flush too, or the app hangs until the idle timeout.
#[tokio::test]
async fn flushed_execute_with_a_row_limit_records_and_replays_before_sync() {
    cursor_records_and_replays(b'I').await;
}

/// A cursor in an open transaction: the `ReadyForQuery` at the Sync after the flushed executes
/// says "in transaction" in replay, as from the server.
#[tokio::test]
async fn sync_after_flushed_execute_replays_the_recorded_transaction_status() {
    cursor_records_and_replays(b'T').await;
}

/// Records and replays a cursor whose Sync gets `ReadyForQuery` with `tx_status`.
async fn cursor_records_and_replays(tx_status: u8) {
    let execute_one = encode_msg(b'E', b"\0\0\0\0\x01");
    let flush = encode_msg(b'H', b"");
    let first = |sql: &str| {
        [pg_parse("", sql), pg_bind("", &[], &[]), execute_one.clone(), flush.clone()].concat()
    };
    let suspended = encode_msg(b's', b"");
    let row = |n: &str| Backend::data_row(&[Some(n.to_owned())]);
    let first_reply = [encode_msg(b'1', b""), encode_msg(b'2', b""), row("1"), suspended].concat();
    let second = [execute_one.clone(), flush.clone()].concat();
    let second_reply = [row("2"), Backend::command_complete("SELECT 2")].concat();
    let (sync, ready) = (encode_msg(b'S', b""), Backend::ready(tx_status));
    let rounds = |sql: &str| {
        [(first(sql), first_reply.clone()), (second.clone(), second_reply.clone())]
            .into_iter()
            .chain([(sync.clone(), ready.clone())])
            .collect::<Vec<_>>()
    };
    let mut steps = vec![(pg_startup_message(), [auth(0), session()].concat())];
    steps.extend(rounds("select n from t"));
    let (upstream, server) = scripted(steps).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = connect_and_start(addr, &[auth(0), session()].concat()).await;
    let tagged = rounds("/*reproit:op1*/ select n from t");
    for (send, want) in &tagged {
        assert_eq!(&exchange(&mut client, send, want).await, want);
    }
    drop(client);
    server.await.unwrap();
    let op = Attribution::Op("op1".to_owned().try_into().unwrap());
    let ops: Vec<_> =
        hub.effects().into_iter().skip(1).map(|(a, _, support)| (a, support)).collect();
    assert_eq!(ops, [(op.clone(), false), (op, false)], "each batch is a call of the op");

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &replay_hub).await;
    let mut client = connect_and_start(addr, &[auth(0), session()].concat()).await;
    for (send, want) in &tagged {
        let got = tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, send, want));
        assert_eq!(&got.await.expect("replay answers each Flush"), want);
    }
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 0));
}

#[tokio::test]
async fn flushed_prepare_error_waits_for_sync() {
    // A diverged flushed prepare gets its error at once, and ReadyForQuery only after Sync.
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = replay_client(addr).await;
    let error = error_response("XX000", DIVERGED);
    let prepare = asyncpg_prepare("select $1::int");
    let got = tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, &prepare, &error));
    assert_eq!(got.await.expect("replay answers before Sync"), error);
    let ready = Backend::ready(b'I');
    assert_eq!(exchange(&mut client, &encode_msg(b'S', b""), &ready).await, ready);
    assert_eq!(stats.snapshot().divergent_replies, 1);
}

#[tokio::test]
async fn answered_prepare_keeps_declared_parameter_types() {
    // Replay describes each parameter with its declared type, or a driver that declares uuid or
    // int8 encodes its arguments as text. An undeclared type stays a counted guess until the
    // app binds the statement, which `reproit create` needs to trust a failure.
    let sql = "select n from t where id = $1 and big = $2 and name = $3";
    let step = PgStep { sql: sql.into(), params: vec![], execute: false };
    let none =
        Answer::Rows { columns: vec![], types: vec![], rows: vec![], command: String::new() };
    let hub = Arc::new(FakeHub::default());
    hub.answer(&Call::Postgres { steps: vec![step] }, Replayed::Answer(none));
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = replay_client(addr).await;
    // Parse declares uuid (2950) and int8 (20), and leaves $3 to the server (0).
    let mut parse = format!("s1\0{sql}\0").into_bytes();
    parse.extend([0, 3]);
    parse.extend([2950u32, 20, 0].iter().flat_map(|oid| oid.to_be_bytes()));
    let prepare = [encode_msg(b'P', &parse), encode_msg(b'D', b"Ss1\0"), encode_msg(b'H', b"")];
    let types = Backend::parameter_description(&[2950, 20, 25]);
    let want = [encode_msg(b'1', b""), types, encode_msg(b'n', b"")].concat();
    assert_eq!(exchange(&mut client, &prepare.concat(), &want).await, want);
    assert_eq!(stats.snapshot().guessed_unbound, 1);
    let bind = pg_bind("s1", &[Some("a"), Some("1"), Some("b")], &[]);
    let want = [error_response("XX000", DIVERGED), Backend::ready(b'I')].concat();
    assert_eq!(exchange(&mut client, &[bind, encode_msg(b'S', b"")].concat(), &want).await, want);
    assert_eq!(stats.snapshot().guessed_unbound, 0, "the app bound the statement");
}
