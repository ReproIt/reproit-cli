//! A statement that an earlier request prepared (Npgsql `MaxAutoPrepare`): the recorded run has
//! only Bind and Execute, and a fresh replay process sends Parse, Bind, Describe, and Execute.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, pg_bind, pg_parse, pg_startup_message, pg_step, scripted, start};
use reproit_proxy::{
    Attribution, Backend, Mode, PostgresProxy, Replayed, encode_msg, error_response,
};
use reproit_record::{Body, Call, PgStep, PgType, Reply};
use tokio::net::TcpStream;

const SELECT: &str = "select n, name from t where id = $1";
const UPDATE: &str = "update t set n = 1 where id = $1";

fn session() -> Vec<u8> {
    [encode_msg(b'R', &[0; 4]), Backend::backend_key(42, 0), Backend::ready(b'I')].concat()
}

fn sync() -> Vec<u8> {
    encode_msg(b'S', b"")
}

/// Bind with the parameter "7" and binary results, then Execute.
fn run(statement: &str) -> Vec<u8> {
    [pg_bind(statement, &[Some("7")], &[1]), encode_msg(b'E', &[0; 5])].concat()
}

/// Parse, Bind, Describe of the portal, Execute.
fn prepare_and_run(statement: &str, sql: &str) -> Vec<u8> {
    let bind = pg_bind(statement, &[Some("7")], &[1]);
    let execute = encode_msg(b'E', &[0; 5]);
    [pg_parse(statement, sql), bind, encode_msg(b'D', b"P\0"), execute].concat()
}

fn columns(binary: &[bool]) -> Vec<u8> {
    let names = ["n".to_owned(), "name".to_owned()];
    Backend::typed_row_description(&names, &[PgType::Int4, PgType::Text], binary)
}

fn done(tag: u8) -> Vec<u8> {
    encode_msg(tag, b"")
}

fn row() -> Vec<u8> {
    let row = Backend::data_row(&[Some(7i32.to_be_bytes().to_vec()), Some(b"lamp".to_vec())]);
    [row, Backend::command_complete("SELECT 1")].concat()
}

/// Records the exchanges on one connection and returns the hub. The app gets the server's bytes.
async fn record(rounds: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>) -> Arc<FakeHub> {
    let mut script = vec![(pg_startup_message(), session())];
    script.extend(rounds.iter().map(|(_, up, reply)| (up.clone(), reply.clone())));
    let (upstream, server) = scripted(script).await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream, tls: None };
    let (addr, stats) = start(PostgresProxy::new(mode), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &pg_startup_message(), &session()).await, session());
    for (send, _, reply) in &rounds {
        assert_eq!(&exchange(&mut client, send, reply).await, reply, "the app gets the same bytes");
    }
    drop(client);
    server.await.unwrap();
    assert_eq!(stats.snapshot().fail_open, 0);
    hub
}

/// Sends `messages` on a new replay connection, where the engine finds `reply` for `steps`.
async fn replay(steps: Vec<PgStep>, reply: &Reply, messages: &[u8], want: &[u8]) {
    let hub = Arc::new(FakeHub::default());
    hub.answer(&Call::Postgres { steps }, Replayed::Recorded(reply.clone()));
    let startup = Reply::Postgres { wire: Body::from_bytes(&session()[9..]) };
    hub.answer(&Call::Postgres { steps: vec![] }, Replayed::Recorded(startup));
    let (addr, stats) = start(PostgresProxy::new(Mode::Replay), &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &pg_startup_message(), &session()).await, session());
    assert_eq!(exchange(&mut client, messages, want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 0));
}

fn step(sql: &str, execute: bool) -> PgStep {
    let params = if execute { vec![Some(Body::Text("7".into()))] } else { vec![] };
    pg_step(sql, params, execute)
}

#[tokio::test]
async fn a_run_of_an_earlier_statement_replays_on_a_fresh_connection() {
    let cold = [done(b'1'), done(b'2'), columns(&[true]), row(), Backend::ready(b'I')].concat();
    let warm = [done(b'2'), row(), Backend::ready(b'I')].concat();
    let described = [done(b'2'), columns(&[true]), row(), Backend::ready(b'I')].concat();
    let op = Attribution::Op("op1".to_owned().try_into().unwrap());
    for (tag, owner) in [("", Attribution::Boot), ("/*reproit:op1*/ ", op)] {
        let first = [prepare_and_run("_auto0", &format!("{tag}{SELECT}")), sync()].concat();
        let stripped = [prepare_and_run("_auto0", SELECT), sync()].concat();
        let again = [run("_auto0"), sync()].concat();
        let rounds =
            vec![(first, stripped, cold.clone()), (again.clone(), again.clone(), warm.clone())];
        let effects = record(rounds).await.effects();
        let (attribution, effect, support) = &effects[2];
        assert_eq!((attribution, *support), (&owner, false));
        assert_eq!(effect.call, Call::Postgres { steps: vec![step(SELECT, true)] });
        let wire = Body::from_bytes(&described);
        assert_eq!(effect.reply, Reply::Postgres { wire }, "with the columns in binary format");

        // Npgsql can run the statement unnamed first, as `reproit` starts the app again.
        let fresh = [prepare_and_run("", SELECT), sync()].concat();
        let steps = vec![step(SELECT, false), step(SELECT, true)];
        replay(steps, &effect.reply, &fresh, &cold).await;
        // Only the Bind of a warm connection gets no description.
        let prepared = [pg_parse("s", SELECT), run("s"), sync()].concat();
        let want = [done(b'1'), warm.clone()].concat();
        let steps = vec![step(SELECT, false), step(SELECT, true)];
        replay(steps, &effect.reply, &prepared, &want).await;
    }
}

#[tokio::test]
async fn a_batch_of_earlier_statements_replays_on_a_fresh_connection() {
    let updated = Backend::command_complete("UPDATE 1");
    let (none, ready) = (done(b'n'), Backend::ready(b'I'));
    let first = [prepare_and_run("a", UPDATE), prepare_and_run("b", SELECT), sync()].concat();
    let cold = [
        [done(b'1'), done(b'2'), none, updated.clone()].concat(),
        [done(b'1'), done(b'2'), columns(&[true]), row(), ready.clone()].concat(),
    ]
    .concat();
    let again = [run("a"), run("b"), sync()].concat();
    let warm = [done(b'2'), updated, done(b'2'), row(), ready].concat();
    let rounds = vec![(first.clone(), first.clone(), cold.clone()), (again.clone(), again, warm)];
    let effects = record(rounds).await.effects();
    let effect = &effects[2].1;
    assert_eq!(effect.call, Call::Postgres { steps: vec![step(UPDATE, true), step(SELECT, true)] });
    let steps = [UPDATE, SELECT].iter().flat_map(|sql| [step(sql, false), step(sql, true)]);
    replay(steps.collect(), &effect.reply, &first, &cold).await;
}

/// The columns belong to the statement and not to its name, and a server error ends the reply.
#[tokio::test]
async fn unknown_columns_and_errors_stay_as_the_server_sent_them() {
    let cold = [done(b'1'), done(b'2'), columns(&[true]), row(), Backend::ready(b'I')].concat();
    let first = [prepare_and_run("s", SELECT), sync()].concat();
    // The same name for another statement, which nothing describes.
    let other = [pg_parse("s", UPDATE), run("s"), sync()].concat();
    let updated = [Backend::command_complete("UPDATE 1"), Backend::ready(b'I')].concat();
    let other_reply = [done(b'1'), done(b'2'), updated].concat();
    let failed = [error_response("23505", "duplicate key"), Backend::ready(b'I')].concat();
    let again = [run("s"), sync()].concat();
    let rounds = vec![
        (first.clone(), first, cold),
        (other.clone(), other, other_reply.clone()),
        (again.clone(), again, failed.clone()),
    ];
    let effects = record(rounds).await.effects();
    let wire = |at: usize| effects[at].1.reply.clone();
    assert_eq!(wire(2), Reply::Postgres { wire: Body::from_bytes(&other_reply) });
    assert_eq!(wire(3), Reply::Postgres { wire: Body::from_bytes(&failed) });
    let fresh = [prepare_and_run("", UPDATE), sync()].concat();
    let steps = vec![step(UPDATE, false), step(UPDATE, true)];
    replay(steps, &wire(3), &fresh, &failed).await;
}
