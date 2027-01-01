//! `reproit` and `reproit check`, cold and with `--warm`, for an app that spells a transaction
//! command in another way than the recorded one. The app is this test binary again, and it speaks
//! the wire protocol of each database.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

use reproit_cli::project::Project;
use reproit_proxy::mssql_codec::{LOGIN7, SQL_BATCH, encode_message, mssql_message};
use reproit_proxy::{Backend, encode_msg, encode_packet, mysql_packet, pg_frame};
use reproit_record::{
    Body, Call, Capture, CaptureId, Effect, Kind, MssqlKind, PgStep, Protocol, Reply,
};
use serde_json::{Value, json};

mod common;
#[path = "../../proxy/tests/mssql_wire/mod.rs"]
mod mssql_wire;
use common::{reproit, text};
use mssql_wire::{batch_payload, login7, prelogin};

/// Set: `tx_app` runs.
const APP_ENV: &str = "REPROIT_TEST_TX_APP";

/// The recorded SQL, the SQL of the app now, and whether both are equal only with the default
/// modes of the server.
type Same = (&'static str, &'static str, bool);

struct Database {
    protocol: Protocol,
    same: &'static [Same],
    other: &'static [(&'static str, &'static str)],
}

const DATABASES: &[Database] = &[
    Database {
        protocol: Protocol::Postgres,
        same: &[
            ("BEGIN;", "BEGIN ISOLATION LEVEL READ COMMITTED;", true),
            ("BEGIN", "START TRANSACTION", false),
            ("COMMIT", "END TRANSACTION", false),
            ("ROLLBACK", "ROLLBACK WORK", false),
        ],
        other: &[
            ("BEGIN", "BEGIN ISOLATION LEVEL REPEATABLE READ"),
            ("BEGIN", "BEGIN ISOLATION LEVEL SERIALIZABLE"),
            ("BEGIN", "BEGIN ISOLATION LEVEL READ UNCOMMITTED"),
            ("BEGIN", "BEGIN READ ONLY"),
            ("BEGIN", "BEGIN DEFERRABLE"),
            ("ROLLBACK", "ROLLBACK TO SAVEPOINT s"),
            ("COMMIT", "PREPARE TRANSACTION 'x'"),
            ("BEGIN", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            ("ROLLBACK", "ROLLBACK AND CHAIN"),
        ],
    },
    Database {
        protocol: Protocol::Mysql,
        same: &[
            ("BEGIN", "START TRANSACTION", false),
            ("START TRANSACTION", "START TRANSACTION READ WRITE", true),
            ("COMMIT", "COMMIT WORK", false),
            ("ROLLBACK WORK", "ROLLBACK", false),
        ],
        other: &[
            ("START TRANSACTION", "START TRANSACTION WITH CONSISTENT SNAPSHOT"),
            ("START TRANSACTION", "START TRANSACTION READ ONLY"),
            ("COMMIT", "COMMIT AND CHAIN"),
            ("ROLLBACK", "ROLLBACK NO RELEASE"),
            ("BEGIN", "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
            ("BEGIN", "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        ],
    },
    Database {
        protocol: Protocol::Mssql,
        same: &[
            ("BEGIN TRAN", "BEGIN TRANSACTION", false),
            ("COMMIT", "COMMIT TRAN", false),
            ("ROLLBACK TRANSACTION", "ROLLBACK", false),
        ],
        other: &[
            ("BEGIN TRAN", "BEGIN TRAN foo"),
            ("BEGIN TRAN", "BEGIN TRAN foo WITH MARK 'm'"),
            ("BEGIN TRAN", "SAVE TRAN s"),
            ("ROLLBACK", "ROLLBACK TRAN foo"),
            ("BEGIN TRAN", "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        ],
    },
];

fn recorded(protocol: Protocol, sql: &str) -> Effect {
    let (text, params) = (sql.to_owned(), vec![]);
    let (call, reply) = match protocol {
        Protocol::Postgres => {
            let step = PgStep { sql: text, execute: true, ..PgStep::default() };
            let tag = sql.split([' ', ';']).next().unwrap();
            let wire = [Backend::command_complete(tag), Backend::ready(b'I')].concat();
            let wire = Body::from_bytes(&wire);
            (Call::Postgres { steps: vec![step] }, Reply::Postgres { wire })
        }
        Protocol::Mysql => {
            let wire = Body::from_bytes(&encode_packet(1, &[0, 0, 0, 2, 0, 0, 0]));
            (Call::Mysql { sql: text, params, execute: true }, Reply::Mysql { wire })
        }
        _ => {
            let (kind, declared, params) = (MssqlKind::Batch, String::new(), vec![]);
            let wire = Body::from_bytes(&mssql_wire::done_reply());
            (Call::Mssql { kind, sql: text, declared, params }, Reply::Mssql { wire })
        }
    };
    Effect::new(call, reply)
}

/// A success check that recorded `was`, for an app that now sends `now`.
fn capture(protocol: Protocol, n: u32, was: &str, now: &str) -> Capture {
    let ms = 1_797_166_490_000 + u64::from(n);
    let mut capture = common::failed_capture(ms, None);
    capture.id = CaptureId::new(ms, n);
    capture.op_id = format!("op{n}").try_into().unwrap();
    (capture.kind, capture.outcome.status) = (Kind::Success, 200);
    let calls = json!({"protocol": protocol, "sql": now});
    capture.ticks.values.insert("call".to_owned(), vec![calls]);
    capture.effects = vec![recorded(protocol, was)];
    capture
}

fn project(dir: &Path, captures: &[Capture]) -> Project {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let argv = ["init", "--", &exe, "--exact", "tx_app", "--nocapture", "--", "--port", "8000"];
    let init = reproit(dir, &[], &argv);
    assert!(init.status.success(), "{init:?}");
    let project = Project::at(dir.to_path_buf()).unwrap();
    for capture in captures {
        project.write_check(capture).unwrap();
    }
    project
}

fn check(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = reproit(dir, &[(APP_ENV, "1")], &[&["check", "--jobs", "4"], args].concat());
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code(), if stdout.is_empty() { text(&out) } else { stdout })
}

#[test]
fn the_same_command_passes_with_a_note_cold_and_warm() {
    for Database { protocol, same, .. } in DATABASES {
        let tmp = tempfile::tempdir().unwrap();
        let numbered = (1..).zip(*same);
        let captures: Vec<_> =
            numbered.map(|(n, (was, now, _))| capture(*protocol, n, was, now)).collect();
        project(tmp.path(), &captures);
        for mode in [&[][..], &["--warm"]] {
            let with = |flags: &[&str]| check(tmp.path(), &[mode, flags].concat());
            let (code, json) = with(&["--json"]);
            let json: Value = serde_json::from_str(&json).expect(&json);
            assert_eq!(code, Some(0), "{json}");
            if !mode.is_empty() {
                assert_eq!(json["warm"]["warm"], same.len(), "no cold fallback: {json}");
            }
            let (shown, markdown) = (with(&[]).1, with(&["--markdown"]).1);
            for (at, (was, now, defaults)) in same.iter().enumerate() {
                let want = json!([{"recorded": was, "replayed": now, "calls": 1,
                    "needs_server_defaults": defaults}]);
                assert_eq!(json["checks"][at]["transaction_equivalents"], want, "{json}");
                let note = format!("NOTE: replay matched `{now}` to the recorded `{was}` (1 call)");
                for text in [&shown, &markdown] {
                    let line = text.lines().find(|line| line.contains(&note)).expect(text);
                    assert_eq!(line.contains("keep the default transaction modes"), *defaults);
                }
            }
        }
    }
}

#[test]
fn another_command_diverges_without_a_note_cold_and_warm() {
    for Database { protocol, other, .. } in DATABASES {
        let tmp = tempfile::tempdir().unwrap();
        let numbered = (1..).zip(*other);
        let captures: Vec<_> =
            numbered.map(|(n, (was, now))| capture(*protocol, n, was, now)).collect();
        project(tmp.path(), &captures);
        for mode in [&["--json"][..], &["--json", "--warm"]] {
            let (code, json) = check(tmp.path(), mode);
            let json: Value = serde_json::from_str(&json).expect(&json);
            assert_eq!(code, Some(3), "{json}");
            for (at, (_, now)) in other.iter().enumerate() {
                let check = &json["checks"][at];
                assert_eq!(check["result"], "diverged", "{now}: {check}");
                assert!(check["diverged"]["actual"].to_string().contains(now), "{check}");
                assert!(check["transaction_equivalents"].is_null(), "{check}");
            }
        }
    }
}

/// `reproit <id>` shows the note too, also when a later call diverges.
#[tokio::test]
async fn a_single_replay_shows_the_note_of_a_match_before_a_divergence() {
    let tmp = tempfile::tempdir().unwrap();
    let (was, now) = ("BEGIN", "BEGIN WORK");
    let mut capture = capture(Protocol::Postgres, 1, was, now);
    let project = project(tmp.path(), &[]);
    for diverges in [false, true] {
        if diverges {
            let calls = capture.ticks.values.get_mut("call").unwrap();
            calls.push(json!({"protocol": "postgres", "sql": "SELECT 1 FROM t"}));
        }
        project.store.save(&capture).await.unwrap();
        let out = reproit(tmp.path(), &[(APP_ENV, "1")], &[capture.id.as_str()]);
        let shown = text(&out);
        assert_eq!(out.status.code(), Some(if diverges { 3 } else { 0 }), "{shown}");
        assert!(shown.contains("NOTE: replay matched `BEGIN WORK`"), "{shown}");
    }
}

/// The connection options of the app change what a `BEGIN` without modes means.
#[test]
fn a_default_mode_diverges_when_the_connection_sets_others() {
    let tmp = tempfile::tempdir().unwrap();
    let now = "BEGIN ISOLATION LEVEL READ COMMITTED";
    let captures = [1, 2].map(|n| {
        let mut capture = capture(Protocol::Postgres, n, "BEGIN", now);
        let options = ["", "-c default_transaction_isolation=serializable"][n as usize - 1];
        capture.ticks.values.get_mut("call").unwrap()[0]["options"] = json!(options);
        capture
    });
    project(tmp.path(), &captures);
    for mode in [&["--json"][..], &["--json", "--warm"]] {
        let json: Value = serde_json::from_str(&check(tmp.path(), mode).1).unwrap();
        let results = [0, 1].map(|at| json["checks"][at]["result"].as_str().unwrap());
        assert_eq!(results, ["pass", "diverged"], "{json}");
    }
}

#[test]
fn tx_app() {
    if std::env::var(APP_ENV).is_err() {
        return;
    }
    common::serve(1000, |start| {
        let calls = start["ticks"]["values"]["call"].as_array().unwrap();
        let ok = calls.iter().all(|call| {
            let sql = call["sql"].as_str().unwrap();
            match call["protocol"].as_str().unwrap() {
                "postgres" => postgres(sql, call["options"].as_str().unwrap_or_default()),
                "mysql" => mysql(sql),
                _ => mssql(sql),
            }
        });
        let status = if ok { 200 } else { 500 };
        (status, Some(json!({"status": status, "error": null})), String::new())
    });
}

/// The proxy that the variable `name` points at, as a URL or as an ADO.NET string.
fn connect(name: &str) -> TcpStream {
    let value = std::env::var(name).unwrap();
    let addr = match value.split_once("Server=") {
        Some((_, rest)) => rest.split(';').next().unwrap().replace(',', ":"),
        None => value.split(['@', '/']).find(|part| part.starts_with("127.0.0.1:")).unwrap().into(),
    };
    TcpStream::connect(addr).unwrap()
}

/// Reads until `parse` finds a message at the start, and returns it.
fn next<T>(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    parse: impl Fn(&[u8]) -> Option<(T, usize)>,
) -> T {
    loop {
        if let Some((message, used)) = parse(buf) {
            buf.drain(..used);
            return message;
        }
        let mut chunk = [0; 4096];
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0, "the proxy closed the connection");
        buf.extend_from_slice(&chunk[..read]);
    }
}

/// True when the server took the statement. The same for the two functions below.
fn postgres(sql: &str, options: &str) -> bool {
    let (mut stream, mut buf) = (connect("DATABASE_URL"), Vec::new());
    let mut ready = |stream: &mut TcpStream| {
        let mut ok = true;
        loop {
            match next(stream, &mut buf, |buf| pg_frame(buf).unwrap()).tag {
                b'Z' => return ok,
                tag => ok &= tag != b'E',
            }
        }
    };
    let startup = format!("\0\x03\0\0user\0t\0options\0{options}\0\0");
    let len = u32::try_from(startup.len() + 4).unwrap().to_be_bytes();
    stream.write_all(&[&len[..], startup.as_bytes()].concat()).unwrap();
    ready(&mut stream);
    stream.write_all(&encode_msg(b'Q', &[sql.as_bytes(), b"\0"].concat())).unwrap();
    ready(&mut stream)
}

fn mysql(sql: &str) -> bool {
    let (mut stream, mut buf) = (connect("MYSQL_URL"), Vec::new());
    let mut reply = |stream: &mut TcpStream| {
        next(stream, &mut buf, |buf| mysql_packet(buf).unwrap()).payload[0] == 0
    };
    reply(&mut stream);
    let caps: u32 = 0x200 | 0x8000 | 1 << 24;
    let login = [&caps.to_le_bytes()[..], &[0, 0, 0, 1, 45], &[0; 23], b"root\0\0"].concat();
    stream.write_all(&encode_packet(1, &login)).unwrap();
    assert!(reply(&mut stream));
    stream.write_all(&encode_packet(0, &[b"\x03", sql.as_bytes()].concat())).unwrap();
    reply(&mut stream)
}

fn mssql(sql: &str) -> bool {
    const ERROR: u8 = 0xAA;
    let (mut stream, mut buf) = (connect("MSSQL_URL"), Vec::new());
    let login = encode_message(LOGIN7, &login7("sa", "x", "shop", |_| {}), 4096, 0);
    let batch = encode_message(SQL_BATCH, &batch_payload(sql), 4096, 0);
    let mut ok = false;
    for message in [prelogin(2, 0), login, batch] {
        stream.write_all(&message).unwrap();
        let reply = next(&mut stream, &mut buf, |buf| mssql_message(buf).unwrap());
        ok = reply.payload[0] != ERROR;
    }
    ok
}
