//! Postgres pipelines and connection state in captures: a failed statement in a pipeline, the
//! cancel key, and statements that SQL removes.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, exchange, pg_bind, pg_parse, pg_startup_message, scripted, start};
use reproit_proxy::{
    Backend, Mode, PostgresProxy, encode_msg, error_response, parse_frontend, pg_frame,
};
use reproit_record::{Call, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn session(secret: u32) -> Vec<u8> {
    let ok = encode_msg(b'R', &0u32.to_be_bytes());
    [ok, Backend::backend_key(42, secret), Backend::ready(b'I')].concat()
}

/// Parse, Bind, and Execute of `sql`, then `end` (Flush `H` or Sync `S`).
fn statement(sql: &str, end: u8) -> Vec<u8> {
    let run = encode_msg(b'E', b"\0\0\0\0\0");
    [pg_parse("", sql), pg_bind("", &[], &[]), run, encode_msg(end, b"")].concat()
}

fn rows(value: &str) -> Vec<u8> {
    let row = Backend::data_row(&[Some(value.to_owned())]);
    let head = [encode_msg(b'1', b""), encode_msg(b'2', b""), row].concat();
    [head, Backend::command_complete("SELECT 1"), Backend::ready(b'I')].concat()
}

/// The last SQL and the reply text of each recorded call.
fn calls(hub: &FakeHub) -> Vec<(String, String)> {
    let text = |call: &Call, reply: &Reply| match (call, reply) {
        (Call::Postgres { steps }, Reply::Postgres { wire }) => {
            let sql = steps.last().map_or("", |step| &step.sql).to_owned();
            (sql, String::from_utf8_lossy(&wire.to_bytes().unwrap()).into_owned())
        }
        other => panic!("not postgres: {other:?}"),
    };
    hub.effects().iter().map(|(_, effect, _)| text(&effect.call, &effect.reply)).collect()
}

/// psycopg 3 flushes after each statement of a pipeline. After an error the server skips to
/// Sync, and the calls it skips must not take the replies of later queries.
#[tokio::test]
async fn a_failed_statement_in_a_pipeline_does_not_shift_later_replies() {
    let failed = error_response("22012", "division by zero");
    let skipped = [statement("select 'AAA'", b'H'), statement("select 'BBB'", b'H')].concat();
    let end = [skipped, encode_msg(b'S', b"")].concat();
    let steps = vec![
        (pg_startup_message(), session(7)),
        (statement("select 1/0", b'H'), failed),
        (end, Backend::ready(b'I')),
        (statement("select 'CCC'", b'S'), rows("CCC")),
    ];
    let (upstream, _server) = scripted(steps.clone()).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    for (send, reply) in &steps {
        assert_eq!(&exchange(&mut client, send, reply).await, reply);
    }
    let calls = calls(&hub);
    let sql: Vec<&str> = calls.iter().map(|(sql, _)| sql.as_str()).collect();
    assert_eq!(sql, ["", "select 1/0", "select 'CCC'"], "a skipped call has no reply to record");
    assert!(calls[1].1.contains("division by zero") && calls[2].1.contains("CCC"), "{calls:?}");
    assert_eq!(stats.snapshot().fail_open, 0);

    // Replay skips to Sync too, so the calls with no recorded reply are no divergence.
    let replay = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &replay).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    exchange(&mut client, &steps[0].0, &session(0)).await;
    for (send, reply) in &steps[1..] {
        assert_eq!(&exchange(&mut client, send, reply).await, reply);
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// Logs in through a record proxy and sends a failing query. The upstream has answered with
/// `error` only, and its socket comes back with the one of the app.
async fn failing_query(error: &[u8]) -> (TcpStream, TcpStream, Arc<FakeHub>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(&pg_startup_message()).await.unwrap();
    let (mut server, _) = listener.accept().await.unwrap();
    server.read_exact(&mut vec![0; pg_startup_message().len()]).await.unwrap();
    server.write_all(&session(7)).await.unwrap();
    client.read_exact(&mut vec![0; session(7).len()]).await.unwrap();
    let query = statement("select 1/0", b'S');
    client.write_all(&query).await.unwrap();
    server.read_exact(&mut vec![0; query.len()]).await.unwrap();
    server.write_all(error).await.unwrap();
    (client, server, hub)
}

/// Postgres can send an error and its `ReadyForQuery` apart. An app that fails on the error ends
/// its operation at once, so it must not see the error before the failed query is recorded.
#[tokio::test]
async fn an_error_reaches_the_app_only_after_its_query_is_recorded() {
    let error = error_response("22012", "division by zero");
    let (mut client, mut server, hub) = failing_query(&error).await;
    let mut first = [0; 1];
    let early = tokio::time::timeout(Duration::from_millis(300), client.read(&mut first)).await;
    assert!(early.is_err(), "the app got the error before the query was recorded");
    server.write_all(&Backend::ready(b'I')).await.unwrap();
    client.read_exact(&mut first).await.unwrap();
    let calls = calls(&hub);
    assert_eq!(calls.last().unwrap().0, "select 1/0", "{calls:?}");
    let mut rest = vec![0; error.len() + Backend::ready(b'I').len() - 1];
    client.read_exact(&mut rest).await.unwrap();
    assert_eq!([&first[..], &rest].concat(), [error, Backend::ready(b'I')].concat());
}

/// A fatal error has no `ReadyForQuery`: the server closes, and the app still gets the error.
#[tokio::test]
async fn a_fatal_error_reaches_the_app_when_the_server_closes() {
    let error = error_response("57P01", "terminating connection");
    let (mut client, server, _) = failing_query(&error).await;
    drop(server);
    let mut got = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut got)).await;
    end.expect("the proxy closes the connection").unwrap();
    assert_eq!(got, error);
}

/// A capture never holds the secret that cancels queries of the live session.
#[tokio::test]
async fn the_cancel_key_is_not_recorded() {
    let (upstream, _server) = scripted(vec![(pg_startup_message(), session(0x5EC2_E7AA))]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let real = session(0x5EC2_E7AA);
    assert_eq!(exchange(&mut client, &pg_startup_message(), &real).await, real, "the app needs it");
    while hub.effects().is_empty() {
        tokio::task::yield_now().await;
    }
    let Reply::Postgres { wire } = &hub.effects()[0].1.reply else { panic!("not postgres") };
    let want = [Backend::backend_key(42, 0), Backend::ready(b'I')].concat();
    assert_eq!(wire.to_bytes().unwrap(), want);
}

/// SQL that removes statements also forgets their names, so that they do not fill the limit of
/// 10,000 names, which ends the recording of the connection.
#[test]
fn deallocate_and_discard_forget_statements() {
    let mut trip = reproit_proxy::Trip::default();
    let mut feed = |bytes: &[u8]| {
        let mut at = 0;
        while let Some((frame, used)) = pg_frame(&bytes[at..]).unwrap() {
            trip.feed(&mut parse_frontend(&frame).unwrap())?;
            at += used;
        }
        trip.finish();
        Ok::<_, reproit_proxy::ProxyError>(())
    };
    let query = |sql: &str| encode_msg(b'Q', format!("{sql}\0").as_bytes());
    let bind = |name: &str| pg_bind(name, &[], &[]);
    for (name, sql) in [
        ("s1", "DEALLOCATE s1"),
        ("s1", "deallocate prepare S1;"),
        ("Mixed \"q", "DEALLOCATE \"Mixed \"\"q\""),
        ("s1", "DEALLOCATE ALL"),
        ("s1", " discard all ; "),
    ] {
        feed(&[pg_parse(name, "select 1"), pg_parse("", "select 2")].concat()).unwrap();
        feed(&bind(name)).unwrap();
        feed(&query(sql)).unwrap();
        assert!(feed(&bind(name)).is_err(), "{sql} forgets the statement");
        feed(&bind("")).unwrap();
    }
    for sql in ["DEALLOCATE other", "DISCARD PLANS", "select 'DEALLOCATE ALL'"] {
        feed(&pg_parse("s1", "select 1")).unwrap();
        feed(&query(sql)).unwrap();
        feed(&bind("s1")).unwrap();
    }
    // psycopg sends DEALLOCATE as an extended query.
    for n in 0..10_001 {
        feed(&pg_parse(&format!("p{n}"), "select 1")).unwrap();
        feed(&statement(&format!("DEALLOCATE p{n}"), b'S')).unwrap();
    }
}

/// A pool checks an idle connection with an empty query (JDBC `isValid`, pgx `Ping`). It runs at
/// other moments in replay, so it is never a call of the request, and replay always answers it.
#[tokio::test]
async fn a_ping_of_a_pool_is_no_call() {
    let extended = |sql: &str| statement(sql, b'S');
    let empty =
        [encode_msg(b'1', b""), encode_msg(b'2', b""), encode_msg(b'I', b""), Backend::ready(b'I')]
            .concat();
    let simple = |sql: &str| encode_msg(b'Q', format!("{sql}\0").as_bytes());
    let commented = [encode_msg(b'I', b""), Backend::ready(b'I')].concat();
    let steps = vec![
        (pg_startup_message(), session(7)),
        (extended(""), empty),
        (simple("-- ping"), commented),
        (extended("select 'CCC'"), rows("CCC")),
    ];
    let (upstream, _server) = scripted(steps.clone()).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    for (send, reply) in &steps {
        assert_eq!(&exchange(&mut client, send, reply).await, reply);
    }
    let sql: Vec<String> = calls(&hub).into_iter().map(|(sql, _)| sql).collect();
    assert_eq!(sql, ["", "select 'CCC'"], "only the login and the query");

    let replayed = FakeHub::replaying(&hub);
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &replayed).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    exchange(&mut client, &steps[0].0, &session(0)).await;
    // More pings than record saw, and in another order.
    for step in [2, 1, 3, 1, 2] {
        let (send, reply) = &steps[step];
        assert_eq!(&exchange(&mut client, send, reply).await, reply);
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// The same blank query with the tag of a request is a statement of that request, so it is its
/// call.
#[tokio::test]
async fn a_tagged_blank_query_of_a_request_is_recorded() {
    let simple = |sql: &str| encode_msg(b'Q', format!("{sql}\0").as_bytes());
    let empty = [encode_msg(b'I', b""), Backend::ready(b'I')].concat();
    let steps = vec![(pg_startup_message(), session(7)), (simple("-- ping"), empty.clone())];
    let (upstream, _server) = scripted(steps.clone()).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(PostgresProxy::new(Mode::Record { upstream, tls: None }), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    exchange(&mut client, &steps[0].0, &steps[0].1).await;
    assert_eq!(exchange(&mut client, &simple("/*reproit:op1*/-- ping"), &empty).await, empty);
    let sql: Vec<String> = calls(&hub).into_iter().map(|(sql, _)| sql).collect();
    assert_eq!(sql, ["", "-- ping"], "the login and the query of op1");
}
