//! Postgres v3 framing: startup packets, typed messages, the SQL tag, and named statements.

mod common;

use common::{pg_bind, pg_parse, pg_startup};
use reproit_proxy::mssql_request::strip_mssql_tag;
use reproit_proxy::{
    FrontendMsg, PgFrame, Startup, Trip, encode_msg, is_session_sql, parse_frontend, pg_frame,
    startup_frame, strip_sql_tag,
};
use reproit_record::{Body, Call, PgStep};

#[test]
fn startup_packets() {
    let message = pg_startup(196_608, b"user\0u\0\0");
    let cases: Vec<(Vec<u8>, Option<Startup>)> = vec![
        (pg_startup(80_877_103, b""), Some(Startup::Ssl)),
        (pg_startup(80_877_104, b""), Some(Startup::GssEnc)),
        (pg_startup(80_877_102, &[0; 8]), Some(Startup::Cancel(pg_startup(80_877_102, &[0; 8])))),
        (message.clone(), Some(Startup::Message(message.clone()))),
        (message[..6].to_vec(), None),
        (message[..12].to_vec(), None),
    ];
    for (bytes, expected) in cases {
        let got = startup_frame(&bytes).unwrap().map(|(packet, used)| {
            assert_eq!(used, bytes.len());
            packet
        });
        assert_eq!(got, expected, "{bytes:?}");
    }
    assert!(startup_frame(&[0, 0, 0, 4, 0, 0, 0, 0]).is_err(), "length below 8");
    assert!(startup_frame(&pg_startup(0x0002_0000, b"")).is_err(), "protocol 2");
}

#[test]
fn typed_messages() {
    let cases: Vec<(Vec<u8>, FrontendMsg)> = vec![
        (encode_msg(b'Q', b"select 1\0"), FrontendMsg::Query { sql: "select 1".into() }),
        (
            pg_parse("s1", "select $1"),
            FrontendMsg::Parse { name: "s1".into(), sql: "select $1".into(), rest: vec![0, 0] },
        ),
        (
            pg_bind("s1", &[Some("7"), None], &[0, 1]),
            FrontendMsg::Bind {
                portal: String::new(),
                statement: "s1".into(),
                params: vec![Some(b"7".to_vec()), None],
                binary: vec![false, true],
            },
        ),
        (encode_msg(b'D', b"P\0"), FrontendMsg::Describe { kind: b'P', name: String::new() }),
        (encode_msg(b'E', b"\0\0\0\0\0"), FrontendMsg::Execute { portal: String::new() }),
        (encode_msg(b'C', b"Ss1\0"), FrontendMsg::Close { kind: b'S', name: "s1".into() }),
        (encode_msg(b'S', b""), FrontendMsg::Sync),
        (encode_msg(b'H', b""), FrontendMsg::Flush),
        (encode_msg(b'X', b""), FrontendMsg::Terminate),
    ];
    for (bytes, expected) in cases {
        let (frame, used) = pg_frame(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(pg_frame(&bytes[..bytes.len() - 1]).unwrap(), None, "partial");
        assert_eq!(parse_frontend(&frame).unwrap(), expected);
        if let Some(encoded) = expected.encode_sql_msg() {
            assert_eq!(encoded, bytes, "re-encoding is exact");
        }
    }
    assert!(parse_frontend(&PgFrame { tag: b'd', body: vec![1] }).is_err(), "COPY is not followed");
    assert!(pg_frame(&[b'Q', 0, 0, 0, 3]).is_err(), "length below 4");
    assert!(pg_frame(&[b'Q', 0x7f, 0, 0, 0]).is_err(), "over the frame limit");
}

#[test]
fn sql_tags() {
    const CASES: &[(&str, Option<&str>, &str)] = &[
        ("/*reproit:abc123*/ select 1", Some("abc123"), "select 1"),
        ("/*reproit:abc123*/select 1", Some("abc123"), "select 1"),
        (
            "with x as (/*reproit:op-1*/ select 1) select * from x",
            Some("op-1"),
            "with x as (select 1) select * from x",
        ),
        ("/*reproit:a*/ /*reproit:b*/ select 1", Some("a"), "/*reproit:b*/ select 1"),
        ("/*reproit:bad op*/ select 1", None, "/*reproit:bad op*/ select 1"),
        ("/*reproit:abc select 1", None, "/*reproit:abc select 1"),
        ("select 1", None, "select 1"),
        ("select 'it''s', $1 /*reproit:a*/ x", Some("a"), "select 'it''s', $1 x"),
        ("/*reproit:a*/ select '/*reproit:b*/ '", Some("a"), "select '/*reproit:b*/ '"),
        ("select '/*reproit:b*/ ', /*reproit:a*/ 1", Some("a"), "select '/*reproit:b*/ ', 1"),
    ];
    for (sql, tag, rest) in CASES {
        let (got_tag, got_rest) = strip_sql_tag(sql);
        assert_eq!(got_tag.as_ref().map(reproit_record::OpId::as_str), *tag, "{sql}");
        assert_eq!(got_rest, *rest, "{sql}");
    }
}

/// The data of the app stays as it is, also where the servers read the quotes in different ways.
#[test]
fn a_tag_in_a_literal_a_name_or_a_comment_stays() {
    for sql in [
        "INSERT INTO notes(body) VALUES ('see /*reproit:abc*/ here')",
        "select 'it''s /*reproit:abc*/ '",
        r"select 'a\' /*reproit:abc*/ '",
        "select $$ ' /*reproit:abc*/ $$",
        "select $q$ $$ /*reproit:abc*/ $q$",
        r#"select 1 as "x /*reproit:abc*/ ""#,
        "select 1 as `x /*reproit:abc*/ `",
        "select 1 -- it's /*reproit:abc*/ x",
        "select 1 # it's\n, '/*reproit:abc*/ '",
        "select 1 --'\n, '/*reproit:abc*/ '",
        "select 1 /* a /* ' */ ' */, '/*reproit:abc*/ '",
        "select 'open /*reproit:abc*/ ",
    ] {
        assert_eq!(strip_sql_tag(sql), (None, sql.to_owned()));
        assert_eq!(strip_mssql_tag(sql), (None, sql.to_owned()));
    }
    let named = "select [it's] /*reproit:a*/ from t where x = '/*reproit:b*/ '";
    let (tag, rest) = strip_mssql_tag(named);
    assert_eq!(tag.unwrap().as_str(), "a");
    assert_eq!(rest, "select [it's] from t where x = '/*reproit:b*/ '");
}

fn step(sql: &str, params: &[Option<&str>], execute: bool) -> PgStep {
    let params = params.iter().map(|p| p.map(|t| Body::Text(t.into()))).collect();
    common::pg_step(sql, params, execute)
}

/// The step of a round trip that only prepares.
fn prepared(sql: &str, messages: &str) -> PgStep {
    PgStep { messages: messages.to_owned(), ..step(sql, &[], false) }
}

type TripSummary = (Vec<PgStep>, Option<String>, bool);

/// Feeds the messages to one connection and returns each finished round trip.
fn run_trips(messages: &[Vec<u8>]) -> Vec<TripSummary> {
    let mut trip = Trip::default();
    let mut finished = Vec::new();
    for bytes in messages {
        let (frame, _) = pg_frame(bytes).unwrap().unwrap();
        let mut msg = parse_frontend(&frame).unwrap();
        trip.feed(&mut msg).unwrap();
        if matches!(msg, FrontendMsg::Sync | FrontendMsg::Query { .. }) {
            let done = trip.finish();
            let Call::Postgres { steps } = done.call else { panic!("not postgres") };
            finished.push((steps, done.tag.map(|op| op.as_str().to_owned()), done.support));
        }
    }
    finished
}

#[test]
fn round_trips_and_named_statements() {
    struct Case {
        messages: Vec<Vec<u8>>,
        /// Per finished round trip: its steps, tag, and support flag.
        trips: Vec<(Vec<PgStep>, Option<&'static str>, bool)>,
    }
    let sync = encode_msg(b'S', b"");
    let exec = encode_msg(b'E', b"\0\0\0\0\0");
    let cases = vec![
        Case {
            messages: vec![encode_msg(b'Q', b"/*reproit:op1*/ select 1\0")],
            trips: vec![(vec![step("select 1", &[], true)], Some("op1"), false)],
        },
        Case {
            messages: vec![
                pg_parse("", "/*reproit:op2*/ select $1"),
                pg_bind("", &[Some("7")], &[]),
                encode_msg(b'D', b"P\0"),
                exec.clone(),
                sync.clone(),
            ],
            trips: vec![(
                vec![step("select $1", &[], false), step("select $1", &[Some("7")], true)],
                Some("op2"),
                false,
            )],
        },
        Case {
            messages: vec![
                pg_parse("s1", "select $1"),
                encode_msg(b'D', b"Ss1\0"),
                sync.clone(),
                pg_bind("s1", &[None], &[]),
                exec.clone(),
                sync.clone(),
            ],
            trips: vec![
                (vec![prepared("select $1", "PD")], None, true),
                (vec![step("select $1", &[None], true)], None, false),
            ],
        },
        Case {
            messages: vec![
                pg_parse("s1", "select 2"),
                sync.clone(),
                encode_msg(b'C', b"Ss1\0"),
                sync.clone(),
            ],
            // The literal can be a value of the request, so the prepare is not support.
            trips: vec![(vec![prepared("select 2", "P")], None, false), (vec![], None, true)],
        },
    ];
    for case in cases {
        let want: Vec<_> = case
            .trips
            .into_iter()
            .map(|(steps, tag, support)| (steps, tag.map(str::to_owned), support))
            .collect();
        assert_eq!(run_trips(&case.messages), want);
    }
    let mut unknown =
        parse_frontend(&pg_frame(&pg_bind("nope", &[], &[])).unwrap().unwrap().0).unwrap();
    assert!(Trip::default().feed(&mut unknown).is_err(), "bind of an unknown statement");
}

/// `sqlx` and `tokio-postgres` write transaction statements themselves, without a tag. The end and
/// the savepoints go to the op that used the connection, and BEGIN and ROLLBACK are support.
#[test]
fn untagged_transaction_statements_take_the_op_of_their_transaction() {
    let cases = [
        ("SAVEPOINT s", None, true),
        ("COMMIT", None, false),
        ("BEGIN", None, true),
        ("/*reproit:a*/ INSERT INTO t VALUES (1)", Some("a"), false),
        ("SAVEPOINT s", Some("a"), false),
        ("ROLLBACK TO SAVEPOINT s", Some("a"), false),
        ("RELEASE SAVEPOINT s", Some("a"), false),
        ("COMMIT", Some("a"), false),
        ("START TRANSACTION READ ONLY", None, true),
        ("SAVEPOINT s", None, true),
        ("/*reproit:b*/ SELECT 1", Some("b"), false),
        ("ROLLBACK", None, true),
        // A tagged statement keeps its own op, and other SQL gets none.
        ("/*reproit:c*/ ROLLBACK", Some("c"), false),
        ("SELECT 1", None, false),
        ("BEGIN; DELETE FROM t", None, false),
        ("ROLLBACK; DELETE FROM t", None, false),
        ("ROLLBACK PREPARED 'x'", None, false),
        ("COMMIT PREPARED 'x'", None, false),
        ("/*reproit:d*/ BEGIN", Some("d"), false),
        ("COMMIT;", Some("d"), false),
    ];
    let query = |sql: &str| encode_msg(b'Q', format!("{sql}\0").as_bytes());
    let messages: Vec<_> = cases.iter().map(|(sql, ..)| query(sql)).collect();
    for ((sql, tag, support), got) in cases.iter().zip(run_trips(&messages)) {
        assert_eq!((got.1.as_deref(), got.2), (*tag, *support), "{sql}");
    }
}

/// EF Core sets a savepoint around `SaveChanges`, which Npgsql sends with Parse, Bind, and Execute.
#[test]
fn a_savepoint_in_the_extended_protocol_takes_the_op_of_its_transaction() {
    let run = |sql: &str| {
        let [bind, execute] = [pg_bind("", &[], &[]), encode_msg(b'E', b"\0\0\0\0\0")];
        vec![pg_parse("", sql), bind, execute, encode_msg(b'S', b"")]
    };
    let update = "/*reproit:a*/ UPDATE t SET n = 1";
    let sent =
        ["SAVEPOINT \"s\"", update, "SAVEPOINT \"s\"", "RELEASE SAVEPOINT \"s\"", "SELECT 1"];
    let trips = run_trips(&sent.map(run).concat());
    let got: Vec<_> = trips.iter().map(|(_, tag, support)| (tag.as_deref(), *support)).collect();
    let owned = (Some("a"), false);
    assert_eq!(got, [(None, true), owned, owned, owned, (None, false)]);
}

/// Setup and reset SQL that drivers send on a pooled connection is support. Else it goes to the
/// op in flight, and a fresh replay process of a later request diverges on it.
#[test]
fn driver_session_sql_is_support_and_app_sql_is_not() {
    let session = [
        "SELECT @@max_allowed_packet,@@wait_timeout,@@socket",
        "SET NAMES utf8mb4",
        "SHOW VARIABLES LIKE 'lower_case_table_names'",
        "SELECT version();\n\n-- Load types\nSELECT ns.nspname, t.oid FROM pg_type AS t",
        "WITH RECURSIVE typeinfo_tree(oid) AS (SELECT t.oid FROM pg_catalog.pg_type t)",
        "SELECT current_setting('jit') AS cur, set_config('jit', 'off', false) AS new",
        "SELECT pg_advisory_unlock_all();\nCLOSE ALL;\nUNLISTEN *;\nRESET ALL;",
        "DISCARD ALL",
        "/* driver */ DEALLOCATE ALL",
        "SHOW server_version",
        "show transaction isolation level",
        "SELECT enumlabel FROM pg_catalog.pg_enum WHERE enumtypid = $1 ORDER BY enumsortorder",
        "SELECT attname, atttypid FROM pg_catalog.pg_attribute WHERE attrelid = $1",
        "SELECT rngsubtype FROM pg_catalog.pg_range WHERE rngtypid = $1",
    ];
    for sql in session {
        assert!(is_session_sql(sql, false), "{sql}");
    }
    let app = [
        "SELECT id FROM orders WHERE id = $1",
        "SELECT 1",
        "SELECT nextval('order_ids')",
        "SELECT version(); DELETE FROM orders",
        "SELECT @@wait_timeout, (SELECT count(*) FROM orders)",
        "SHOW WARNINGS",
        "",
    ];
    for sql in app {
        assert!(!is_session_sql(sql, false), "{sql}");
    }
    // A tagged SET can hold request values (row-level security), so it stays with its op.
    assert!(!is_session_sql("SET app.user_id = '7'", true));
    assert!(is_session_sql("RESET ALL", true));

    let mut trip = Trip::default();
    for msg in
        [pg_parse("j", "SELECT set_config('jit', $1, false)"), pg_bind("j", &[Some("on")], &[])]
    {
        trip.feed(&mut parse_frontend(&pg_frame(&msg).unwrap().unwrap().0).unwrap()).unwrap();
    }
    trip.feed(&mut FrontendMsg::Execute { portal: String::new() }).unwrap();
    assert!(trip.finish().support, "an executed session statement is support");
}

/// A Parse, a Bind, and their Describes in round trips of their own, as asyncpg sends them for a
/// cursor, have one call key. Their messages tell the replies apart.
#[test]
fn round_trips_that_run_nothing_name_their_messages() {
    let parse =
        || FrontendMsg::Parse { name: "s".into(), sql: "select 1".into(), rest: vec![0, 0] };
    let bind = || FrontendMsg::Bind {
        portal: "p".into(),
        statement: "s".into(),
        params: vec![],
        binary: vec![],
    };
    let describe = |kind| FrontendMsg::Describe { kind, name: "s".into() };
    let execute = || FrontendMsg::Execute { portal: "p".into() };
    let mut trip = Trip::default();
    let mut messages = |msgs: Vec<FrontendMsg>| {
        for mut msg in msgs {
            trip.feed(&mut msg).unwrap();
        }
        let done = trip.finish();
        (done.call.messages().join(","), done.call.key(), done.support)
    };
    let prepare = messages(vec![parse(), describe(b'S')]);
    let bound = messages(vec![bind()]);
    assert_eq!((prepare.0.as_str(), bound.0.as_str()), ("PD", "B"));
    assert_eq!(
        (&prepare.1, prepare.2),
        (&bound.1, bound.2),
        "one key, and the literal keeps both with their op"
    );
    assert_eq!(messages(vec![bind(), describe(b'P')]).0, "BD");
    // A round trip that runs a statement needs none: its key has the statement that it runs.
    assert_eq!(messages(vec![parse(), bind(), describe(b'P'), execute()]).0, "");
}

/// A pool lends a connection to one op after the other. The op that holds it owns the SQL that an
/// ORM writes without a tag, a tag still wins, and an empty hold gives the connection back.
#[test]
fn a_held_connection_gives_its_op_to_untagged_statements() {
    let mut trip = Trip::default();
    let mut run = |sql: &str| {
        let mut msg = FrontendMsg::Query { sql: sql.into() };
        let changed = trip.feed(&mut msg).unwrap();
        let done = trip.finish();
        let tag = done.tag.as_ref().map(ToString::to_string);
        (tag, done.support, done.is_empty(), changed.then_some(msg))
    };
    let op = |name: &str| Some(name.to_owned());
    let blank = Some(FrontendMsg::Query { sql: String::new() });
    assert_eq!(run("/*reproit:hold=op1*/"), (None, false, true, blank.clone()), "not forwarded");
    assert_eq!(run("INSERT INTO t VALUES (1)"), (op("op1"), false, false, None));
    assert_eq!(run("SET app.user_id = '7'").0, op("op1"), "a value of the request");
    assert_eq!(run("/*reproit:op9*/ SELECT 1").0, op("op9"), "a tag wins");
    assert_eq!(run("ROLLBACK").0, None, "it can come after the op ended");
    assert_eq!(run("/*reproit:hold=op2*/").2, true);
    assert_eq!(run("SELECT 2").0, op("op2"));
    assert_eq!(run("/*reproit:hold=*/"), (None, false, true, blank));
    assert_eq!(run("SELECT 3"), (None, false, false, None));
    // Text that only looks like a hold is data of the app.
    for sql in ["SELECT '/*reproit:hold=op1*/'", "/*reproit:hold=op1*/ SELECT 4"] {
        assert_eq!(run(sql).3, None, "{sql}");
        assert_eq!(run("SELECT 5").0, None, "{sql}");
    }
}
