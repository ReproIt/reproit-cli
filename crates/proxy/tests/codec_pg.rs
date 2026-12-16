//! Postgres v3 framing: startup packets, typed messages, the SQL tag, and named statements.

use reproit_proxy::{
    FrontendMsg, PgFrame, Startup, Trip, encode_msg, is_session_sql, parse_frontend, pg_frame,
    startup_frame, strip_sql_tag,
};
use reproit_record::{Body, Call, PgStep};

fn startup(code: u32, extra: &[u8]) -> Vec<u8> {
    let len = u32::try_from(8 + extra.len()).unwrap();
    let mut out = len.to_be_bytes().to_vec();
    out.extend(code.to_be_bytes());
    out.extend(extra);
    out
}

fn bind(statement: &str, params: &[Option<&str>]) -> Vec<u8> {
    let mut body = b"\0".to_vec();
    body.extend(statement.as_bytes());
    body.extend([0, 0, 0]);
    body.extend(u16::try_from(params.len()).unwrap().to_be_bytes());
    for param in params {
        match param {
            Some(text) => {
                body.extend(u32::try_from(text.len()).unwrap().to_be_bytes());
                body.extend(text.as_bytes());
            }
            None => body.extend((-1i32).to_be_bytes()),
        }
    }
    // Result formats: two columns, the second in binary.
    body.extend([0, 2, 0, 0, 0, 1]);
    encode_msg(b'B', &body)
}

fn parse(name: &str, sql: &str) -> Vec<u8> {
    encode_msg(b'P', format!("{name}\0{sql}\0\0\0").as_bytes())
}

#[test]
fn startup_packets() {
    let message = startup(196_608, b"user\0u\0\0");
    let cases: Vec<(Vec<u8>, Option<Startup>)> = vec![
        (startup(80_877_103, b""), Some(Startup::Ssl)),
        (startup(80_877_104, b""), Some(Startup::GssEnc)),
        (startup(80_877_102, &[0; 8]), Some(Startup::Cancel(startup(80_877_102, &[0; 8])))),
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
    assert!(startup_frame(&startup(0x0002_0000, b"")).is_err(), "protocol 2");
}

#[test]
fn typed_messages() {
    let cases: Vec<(Vec<u8>, FrontendMsg)> = vec![
        (encode_msg(b'Q', b"select 1\0"), FrontendMsg::Query { sql: "select 1".into() }),
        (
            parse("s1", "select $1"),
            FrontendMsg::Parse { name: "s1".into(), sql: "select $1".into(), rest: vec![0, 0] },
        ),
        (
            bind("s1", &[Some("7"), None]),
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
    let copy_data = PgFrame { tag: b'd', body: vec![1] };
    assert!(parse_frontend(&copy_data).is_err(), "COPY data is not followed");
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
    ];
    for (sql, tag, rest) in CASES {
        let (got_tag, got_rest) = strip_sql_tag(sql);
        assert_eq!(got_tag.as_ref().map(reproit_record::OpId::as_str), *tag, "{sql}");
        assert_eq!(got_rest, *rest, "{sql}");
    }
}

fn step(sql: &str, params: &[Option<&str>], execute: bool) -> PgStep {
    PgStep {
        sql: sql.into(),
        params: params.iter().map(|p| p.map(|t| Body::Text(t.into()))).collect(),
        execute,
    }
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
                parse("", "/*reproit:op2*/ select $1"),
                bind("", &[Some("7")]),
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
                parse("s1", "select $1"),
                encode_msg(b'D', b"Ss1\0"),
                sync.clone(),
                bind("s1", &[None]),
                exec.clone(),
                sync.clone(),
            ],
            trips: vec![
                (vec![step("select $1", &[], false)], None, true),
                (vec![step("select $1", &[None], true)], None, false),
            ],
        },
        Case {
            messages: vec![
                parse("s1", "select 2"),
                sync.clone(),
                encode_msg(b'C', b"Ss1\0"),
                sync.clone(),
            ],
            trips: vec![(vec![step("select 2", &[], false)], None, true), (vec![], None, true)],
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
    let mut unknown = parse_frontend(&pg_frame(&bind("nope", &[])).unwrap().unwrap().0).unwrap();
    assert!(Trip::default().feed(&mut unknown).is_err(), "bind of an unknown statement");
}

/// Regression: setup and reset SQL that drivers send on a pooled connection went to the op that
/// was in flight, so a fresh replay process of a later request diverged on it.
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
    for msg in [parse("j", "SELECT set_config('jit', $1, false)"), bind("j", &[Some("on")])] {
        trip.feed(&mut parse_frontend(&pg_frame(&msg).unwrap().unwrap().0).unwrap()).unwrap();
    }
    trip.feed(&mut FrontendMsg::Execute { portal: String::new() }).unwrap();
    assert!(trip.finish().support, "an executed session statement is support");
}
