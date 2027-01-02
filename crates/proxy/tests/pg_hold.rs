//! A hold in a `CopyData` message: the SDK sends it in one write with the next statement, so the
//! driver keeps its prepared statements and pays no round trip. Here two pooled connections serve
//! overlapping ops, and no row may reach the capture of another op.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, pg_bind, pg_parse, pg_startup_message, scripted, start};
use reproit_proxy::{Attribution, Backend, Mode, PostgresProxy, encode_msg, error_response};
use reproit_record::Reply;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SELECT: &str = "select v from t where id = $1";

fn session() -> Vec<u8> {
    [encode_msg(b'R', &[0; 4]), Backend::backend_key(42, 0), Backend::ready(b'I')].concat()
}

fn hold(op: &str) -> Vec<u8> {
    encode_msg(b'd', format!("reproit:hold={op}").as_bytes())
}

fn execute(end: u8) -> Vec<u8> {
    [encode_msg(b'E', &[0; 5]), encode_msg(end, b"")].concat()
}

fn run(param: &str) -> Vec<u8> {
    [pg_bind("s", &[Some(param)], &[]), execute(b'S')].concat()
}

fn rows(text: &str, status: u8) -> Vec<u8> {
    let row = Backend::data_row(&[Some(text.to_owned())]);
    let head = [encode_msg(b'2', b""), row].concat();
    [head, Backend::command_complete("SELECT 1"), Backend::ready(status)].concat()
}

fn op(name: &str) -> Attribution {
    Attribution::Op(name.to_owned().try_into().unwrap())
}

/// The reply text of each recorded call of `of`.
fn replies(hub: &FakeHub, of: &Attribution) -> Vec<String> {
    let effects = hub.effects();
    let own = effects.iter().filter(|(to, _, support)| to == of && !support);
    own.map(|(_, effect, _)| {
        let Reply::Postgres { wire } = &effect.reply else { panic!("not postgres") };
        String::from_utf8_lossy(&wire.to_bytes().unwrap()).into_owned()
    })
    .collect()
}

async fn connect(hub: &Arc<FakeHub>, script: Vec<(Vec<u8>, Vec<u8>)>) -> TcpStream {
    let script = [vec![(pg_startup_message(), session())], script].concat();
    let (upstream, _) = scripted(script).await;
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    exchange(&mut client, &pg_startup_message(), &session()).await;
    client
}

/// Each op runs the statement that the first op prepared. The scripted server fails on any other
/// byte, so this also proves that it gets no hold and no second Parse.
#[tokio::test]
async fn overlapping_ops_on_shared_statements_never_mix_rows() {
    const ROUNDS: usize = 200;
    let hub = Arc::new(FakeHub::default());
    let prepare = [pg_parse("s", SELECT), encode_msg(b'S', b"")].concat();
    let prepared = [encode_msg(b'1', b""), Backend::ready(b'I')].concat();
    let connections = [0, 1, 2, 3].map(|c| {
        let (hub, prepare, prepared) = (Arc::clone(&hub), prepare.clone(), prepared.clone());
        tokio::spawn(async move {
            let marks = (0..ROUNDS).map(|n| format!("c{c}n{n}"));
            let calls = marks.clone().map(|m| (run(&m), rows(&format!("row-{m}"), b'I')));
            let script = [(prepare.clone(), prepared.clone())].into_iter().chain(calls);
            let mut client = connect(&hub, script.collect()).await;
            let first = [hold(&format!("c{c}n0")), prepare].concat();
            assert_eq!(exchange(&mut client, &first, &prepared).await, prepared);
            for mark in marks {
                let want = rows(&format!("row-{mark}"), b'I');
                let sent = [hold(&mark), run(&mark)].concat();
                assert_eq!(exchange(&mut client, &sent, &want).await, want);
            }
        })
    });
    for connection in connections {
        connection.await.unwrap();
    }
    for c in 0..4 {
        for n in 0..ROUNDS {
            let own = replies(&hub, &op(&format!("c{c}n{n}")));
            assert_eq!(own.len(), 1, "c{c}n{n}: {own:?}");
            assert!(
                own[0].contains(&format!("row-c{c}n{n}C"))
                    || own[0].contains(&format!("row-c{c}n{n}"))
            );
        }
    }
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(hub.lost.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// The rows of a cursor go to the op that opened it, also after another op got the connection. An
/// empty hold gives the connection back.
#[tokio::test]
async fn a_cursor_stays_with_the_op_that_opened_it() {
    let suspended =
        |text: &str| [Backend::data_row(&[Some(text.to_owned())]), encode_msg(b's', b"")].concat();
    let open = [pg_parse("s", SELECT), pg_bind("s", &[Some("1")], &[]), execute(b'H')].concat();
    let opened = [encode_msg(b'1', b""), encode_msg(b'2', b""), suspended("one")].concat();
    let (next, other) = (execute(b'H'), run("2"));
    let hub = Arc::new(FakeHub::default());
    // The unnamed portal of `run` would replace the cursor, so the other op has its own name.
    let sync = (encode_msg(b'S', b""), Backend::ready(b'T'));
    let named = |name: &[u8], rest: &[u8]| [name, rest].concat();
    let bind = encode_msg(b'B', &named(b"p2\0", b"s\0\0\0\0\x01\0\0\0\x012\0\0"));
    let other_run = [bind, encode_msg(b'E', b"p2\0\0\0\0\0"), encode_msg(b'S', b"")].concat();
    drop(other);
    let script = vec![
        (open.clone(), opened.clone()),
        sync.clone(),
        (other_run.clone(), rows("two", b'T')),
        (next.clone(), suspended("three")),
        sync.clone(),
        (run("3"), rows("four", b'T')),
    ];
    let mut client = connect(&hub, script).await;
    for (op, send, want) in [
        ("op1", open, opened),
        ("op1", sync.0.clone(), sync.1.clone()),
        ("op2", other_run, rows("two", b'T')),
        ("op2", next, suspended("three")),
        ("op2", sync.0.clone(), sync.1.clone()),
        ("", run("3"), rows("four", b'T')),
    ] {
        let sent = [hold(op), send].concat();
        assert_eq!(exchange(&mut client, &sent, &want).await, want);
    }
    let of = |name: &str| replies(&hub, &op(name)).concat();
    assert!(of("op1").contains("one") && of("op1").contains("three"), "{}", of("op1"));
    assert!(of("op2").contains("two") && !of("op2").contains("three"), "{}", of("op2"));
    assert!(replies(&hub, &Attribution::Boot).concat().contains("four"), "nobody holds it");
}

/// A row of a COPY can look like a hold. It still reaches the server, and recording stops.
#[tokio::test]
async fn a_copy_row_that_looks_like_a_hold_reaches_the_server() {
    let copy = encode_msg(b'Q', b"copy t from stdin\0");
    let ready = encode_msg(b'G', &[0, 0, 0]);
    let end = encode_msg(b'c', b"");
    let done = [Backend::command_complete("COPY 1"), Backend::ready(b'I')].concat();
    let hub = Arc::new(FakeHub::default());
    let rows = [hold("op1"), end].concat();
    let script = vec![(copy.clone(), ready.clone()), (rows.clone(), done.clone())];
    let mut client = connect(&hub, script).await;
    assert_eq!(exchange(&mut client, &copy, &ready).await, ready);
    assert_eq!(exchange(&mut client, &rows, &done).await, done);
}

/// Replay keeps the hold to itself too, so the driver gets exactly the replies that it waits for.
#[tokio::test]
async fn replay_answers_a_held_statement_without_a_reply_to_the_hold() {
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(&pg_startup_message()).await.unwrap();
    let mut buf = vec![0; 4096];
    loop {
        let n = client.read(&mut buf).await.unwrap();
        if buf[..n].ends_with(&Backend::ready(b'I')) {
            break;
        }
    }
    client.write_all(&[hold("op1"), encode_msg(b'Q', b";\0")].concat()).await.unwrap();
    let want = [encode_msg(b'I', b""), Backend::ready(b'I')].concat();
    let mut got = vec![0; want.len()];
    client.read_exact(&mut got).await.unwrap();
    assert_eq!(got, want);
    // Other `CopyData` is an error, as before.
    client.write_all(&encode_msg(b'd', b"reproit:hold=not valid")).await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert!(buf[..n].starts_with(&error_response("08P01", "")[..1]));
}
