//! Postgres pipelines and connection state in captures: a failed statement in a pipeline, the
//! cancel key, and statements that SQL removes.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, pg_bind, pg_parse, pg_startup_message, scripted, start};
use reproit_proxy::{
    Backend, Mode, PostgresProxy, encode_msg, error_response, parse_frontend, pg_frame,
};
use reproit_record::{Call, Reply};
use tokio::net::TcpStream;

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
