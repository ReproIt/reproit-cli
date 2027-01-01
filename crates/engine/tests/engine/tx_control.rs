//! A transaction command in another spelling takes the recorded reply only when the server
//! documents both as the same command.

use std::collections::BTreeMap;
use std::sync::Arc;

use reproit_engine::{Control, QueueHub, Relay, Replayer, TxEquivalent};
use reproit_proxy::{Backend, Hub, Replayed, encode_msg};
use reproit_record::{Body, Call, Effect, MssqlKind, PgStep, Protocol, Reply, TraceLink};

use crate::common::{capture, op, request};

fn call(protocol: Protocol, sql: &str) -> Call {
    let sql = sql.to_owned();
    match protocol {
        Protocol::Postgres => {
            Call::Postgres { steps: vec![PgStep { sql, execute: true, ..PgStep::default() }] }
        }
        Protocol::Mysql => Call::Mysql { sql, params: vec![], execute: true },
        Protocol::Mssql => {
            let (declared, params) = (String::new(), vec![]);
            Call::Mssql { kind: MssqlKind::Batch, sql, declared, params }
        }
        other => panic!("no SQL in {other:?}"),
    }
}

fn pg_reply(tag: &str) -> Reply {
    let wire = [Backend::command_complete(tag), Backend::ready(b'T')].concat();
    Reply::Postgres { wire: Body::from_bytes(&wire) }
}

fn effect(protocol: Protocol, sql: &str) -> Effect {
    let wire = Body::from_bytes(b"ok");
    let reply = match protocol {
        Protocol::Postgres => pg_reply("BEGIN"),
        Protocol::Mysql => Reply::Mysql { wire },
        _ => Reply::Mssql { wire },
    };
    Effect::new(call(protocol, sql), reply)
}

fn replayer(effects: Vec<Effect>, support: Vec<Effect>) -> Arc<Replayer> {
    let replayer = Replayer::new(capture(effects, vec![], support), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    replayer
}

/// Spellings of one command. The flag says that some of them name default modes.
const SAME: &[(Protocol, bool, &[&str])] = &[
    (
        Protocol::Postgres,
        true,
        &[
            "BEGIN;",
            "begin work",
            "BEGIN TRANSACTION",
            "START TRANSACTION;",
            "BEGIN ISOLATION LEVEL READ COMMITTED;",
            "START TRANSACTION READ WRITE",
            "BEGIN WORK NOT DEFERRABLE",
            "BEGIN TRANSACTION READ WRITE,ISOLATION LEVEL READ COMMITTED NOT DEFERRABLE",
        ],
    ),
    (
        Protocol::Postgres,
        false,
        &["COMMIT", "COMMIT WORK;", "COMMIT TRANSACTION", "END", "END WORK", "END TRANSACTION"],
    ),
    (Protocol::Postgres, false, &["ROLLBACK", "ROLLBACK WORK", "ROLLBACK TRANSACTION;"]),
    (
        Protocol::Mysql,
        true,
        &["BEGIN", "BEGIN WORK", "START TRANSACTION", "start transaction read write;"],
    ),
    (Protocol::Mysql, false, &["COMMIT", "COMMIT WORK"]),
    (Protocol::Mysql, false, &["ROLLBACK", "ROLLBACK WORK"]),
    (Protocol::Mssql, false, &["BEGIN TRAN", "BEGIN TRANSACTION;"]),
    (Protocol::Mssql, false, &["COMMIT", "COMMIT TRAN", "COMMIT TRANSACTION"]),
    (Protocol::Mssql, false, &["ROLLBACK", "ROLLBACK TRAN", "ROLLBACK TRANSACTION"]),
];

#[test]
fn each_spelling_of_one_command_takes_the_reply_of_each_other() {
    for &(protocol, modes, sqls) in SAME {
        for recorded in sqls {
            for live in sqls.iter().filter(|live| *live != recorded) {
                // As the call of the op, and as a call that no op owns.
                for support in [false, true] {
                    let effects = vec![effect(protocol, recorded)];
                    let (effects, support) =
                        if support { (vec![], effects) } else { (effects, vec![]) };
                    let replayer = replayer(effects, support);
                    let got = replayer.replay(&call(protocol, live));
                    assert!(matches!(got, Some(Replayed::Recorded(_))), "{recorded} {live}");
                    assert!(replayer.divergence().is_none() && replayer.is_complete());
                    let pairs = replayer.tx_equivalents();
                    let [pair] = pairs.as_slice() else { panic!("{recorded} {live}: {pairs:?}") };
                    assert_eq!((&*pair.recorded, &*pair.replayed), (*recorded, *live));
                    assert!(modes || !pair.needs_server_defaults, "{pair:?}");
                }
            }
        }
    }
}

/// Another meaning, or a statement that holds more than the command.
#[test]
fn another_command_diverges() {
    let all: &[(Protocol, &str, &[&str])] = &[
        (
            Protocol::Postgres,
            "BEGIN",
            &[
                "BEGIN ISOLATION LEVEL REPEATABLE READ",
                "BEGIN ISOLATION LEVEL SERIALIZABLE",
                "BEGIN ISOLATION LEVEL READ UNCOMMITTED",
                "BEGIN READ ONLY",
                "BEGIN DEFERRABLE",
                "START TRANSACTION ISOLATION LEVEL READ COMMITTED, READ ONLY",
                "BEGIN READ WRITE READ WRITE",
                "BEGIN READ WRITE,",
                "BEGIN , READ WRITE",
                "START",
                "START WORK",
                "BEGIN; SELECT 1",
                "BEGIN /* x */ WORK",
                "COMMIT",
                "PREPARE TRANSACTION 'x'",
            ],
        ),
        (
            Protocol::Postgres,
            "COMMIT",
            &["COMMIT AND CHAIN", "COMMIT PREPARED 'x'", "PREPARE TRANSACTION 'x'"],
        ),
        (Protocol::Postgres, "ROLLBACK", &["ROLLBACK TO s", "ROLLBACK WORK TO SAVEPOINT s"]),
        (
            Protocol::Mysql,
            "START TRANSACTION",
            &[
                "START TRANSACTION WITH CONSISTENT SNAPSHOT",
                "START TRANSACTION READ ONLY",
                "START TRANSACTION READ WRITE, WITH CONSISTENT SNAPSHOT",
                "BEGIN TRANSACTION",
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
                "BEGIN /*! WORK */",
            ],
        ),
        (
            Protocol::Mysql,
            "COMMIT",
            &["COMMIT AND CHAIN", "COMMIT NO RELEASE", "COMMIT RELEASE", "END", "ROLLBACK"],
        ),
        (
            Protocol::Mysql,
            "ROLLBACK",
            &["ROLLBACK AND CHAIN", "ROLLBACK NO RELEASE", "ROLLBACK TO SAVEPOINT s"],
        ),
        (
            Protocol::Mssql,
            "BEGIN TRAN",
            &["BEGIN", "BEGIN TRAN foo", "BEGIN TRAN foo WITH MARK 'm'", "SAVE TRAN s"],
        ),
        (Protocol::Mssql, "COMMIT", &["COMMIT TRAN foo", "COMMIT TRAN SELECT 1", "END"]),
        (Protocol::Mssql, "ROLLBACK", &["ROLLBACK TRAN foo", "ROLLBACK TRANSACTION s"]),
    ];
    for (protocol, recorded, others) in all {
        for other in *others {
            for (recorded, live) in [(recorded, other), (other, recorded)] {
                // A Postgres ROLLBACK always gets a reply of its own, see `replayer.rs`.
                if *protocol == Protocol::Postgres && *live == "ROLLBACK" {
                    continue;
                }
                let replayer = replayer(vec![effect(*protocol, recorded)], vec![]);
                assert_eq!(replayer.replay(&call(*protocol, live)), None, "{recorded} {live}");
                assert!(replayer.divergence().is_some() && replayer.tx_equivalents().is_empty());
            }
        }
    }
}

/// Replay answers a new `SAVEPOINT` itself. It must not use up the recorded command.
#[test]
fn a_savepoint_does_not_take_the_reply_of_another_command() {
    let replayer = replayer(vec![effect(Protocol::Postgres, "BEGIN")], vec![]);
    let got = replayer.replay(&call(Protocol::Postgres, "SAVEPOINT s"));
    assert!(matches!(got, Some(Replayed::Answer(_))));
    assert!(replayer.calls_served() == 0 && replayer.tx_equivalents().is_empty());
}

/// The first divergence of 25 captures in the durability study: Prefect pull request 22531. A new
/// `SQLAlchemy` connection also sends one more `BEGIN` than the recorded one.
#[test]
fn the_isolation_level_of_prefect_22531_matches() {
    let recorded = effect(Protocol::Postgres, "BEGIN;");
    let replayer = replayer(vec![recorded.clone()], vec![]);
    let live = call(Protocol::Postgres, "BEGIN ISOLATION LEVEL READ COMMITTED;");
    for _ in 0..2 {
        assert_eq!(replayer.replay(&live), Some(Replayed::Recorded(recorded.reply.clone())));
    }
    let pair = TxEquivalent {
        recorded: "BEGIN;".to_owned(),
        replayed: "BEGIN ISOLATION LEVEL READ COMMITTED;".to_owned(),
        needs_server_defaults: true,
        calls: 2,
    };
    assert_eq!(replayer.tx_equivalents(), [pair]);
}

/// The same spelling needs no note, and a `COMMIT` serves one call only.
#[test]
fn equal_commands_give_no_note_and_a_commit_serves_once() {
    let all = ["BEGIN", "COMMIT"].map(|sql| effect(Protocol::Postgres, sql));
    let replayer = replayer(all.to_vec(), vec![]);
    for sql in ["BEGIN", "BEGIN", "COMMIT"] {
        assert!(replayer.replay(&call(Protocol::Postgres, sql)).is_some(), "{sql}");
    }
    assert_eq!(replayer.tx_equivalents(), Vec::new());
    assert_eq!(replayer.replay(&call(Protocol::Postgres, "END")), None);
}

/// A server names `START TRANSACTION` in its reply, and some drivers show that text.
#[test]
fn the_reply_names_the_command_of_the_app() {
    for (recorded, live, tag) in [
        ("BEGIN", "start transaction", "START TRANSACTION"),
        ("START TRANSACTION", "BEGIN", "BEGIN"),
    ] {
        let replayer = replayer(vec![effect(Protocol::Postgres, recorded)], vec![]);
        let got = replayer.replay(&call(Protocol::Postgres, live));
        assert_eq!(got, Some(Replayed::Recorded(pg_reply(tag))));
    }
}

/// A `BEGIN` without modes uses the defaults of its session, and these are not the usual ones.
#[test]
fn a_mode_matches_only_when_the_session_keeps_its_defaults() {
    use Protocol::{Mysql, Postgres};
    let read_only =
        [Backend::parameter_status("default_transaction_read_only", "on"), Backend::ready(b'I')];
    let wire = Body::from_bytes(&read_only.concat());
    let hello = Effect::new(Call::Postgres { steps: vec![] }, Reply::Postgres { wire });
    let cases = [
        (effect(Postgres, "SET default_transaction_isolation = 'serializable'"), true),
        (effect(Postgres, "SET SESSION  CHARACTERISTICS AS TRANSACTION READ ONLY"), true),
        (hello, false),
        (effect(Mysql, "SET SESSION TRANSACTION READ ONLY"), true),
        (effect(Mysql, "SET @@session.transaction_read_only = 1"), true),
    ];
    for (setting, can_be_live) in cases {
        let protocol = setting.call.protocol();
        let (plain, named, synonym) = match protocol {
            Postgres => ("BEGIN", "BEGIN READ WRITE", "BEGIN WORK"),
            _ => ("START TRANSACTION", "START TRANSACTION READ WRITE", "BEGIN"),
        };
        let begin = effect(protocol, plain);
        let recorded = replayer(vec![begin.clone()], vec![setting.clone()]);
        assert_eq!(recorded.replay(&call(protocol, named)), None, "{setting:?}");
        assert!(recorded.replay(&call(protocol, synonym)).is_some(), "{setting:?}");
        if can_be_live {
            let live = replayer(vec![begin], vec![]);
            let _ = live.replay(&setting.call);
            assert_eq!(live.replay(&call(protocol, named)), None, "{setting:?}");
        }
    }
    // Only a read of the setting.
    let read = effect(Postgres, "SHOW default_transaction_isolation");
    let replayer = replayer(vec![effect(Postgres, "BEGIN")], vec![read]);
    assert!(replayer.replay(&call(Postgres, "BEGIN READ WRITE")).is_some());
}

/// In an open transaction a `BEGIN` only warns, but `NOT DEFERRABLE` can fail there.
#[test]
fn a_mode_does_not_match_a_begin_with_a_warning() {
    let mut begin = effect(Protocol::Postgres, "BEGIN");
    let warning = encode_msg(b'N', b"SWARNING\0\0");
    let wire = [warning, Backend::command_complete("BEGIN"), Backend::ready(b'T')].concat();
    begin.reply = Reply::Postgres { wire: Body::from_bytes(&wire) };
    let replayer = replayer(vec![begin], vec![]);
    assert_eq!(replayer.replay(&call(Protocol::Postgres, "BEGIN NOT DEFERRABLE")), None);
    assert!(replayer.replay(&call(Protocol::Postgres, "BEGIN WORK")).is_some());
}

/// A connection keeps its settings for the next capture of a shared process.
#[test]
fn changed_defaults_stay_for_the_next_capture_of_a_process() {
    let serving = || {
        let replayer = replayer(vec![effect(Protocol::Postgres, "BEGIN")], vec![]);
        (Arc::clone(&replayer), QueueHub::new(replayer))
    };
    let named = call(Protocol::Postgres, "BEGIN READ WRITE");
    for by_startup in [false, true] {
        let relay = Relay::new(serving());
        assert!(relay.replay(&named).is_some());
        relay.activate(serving());
        assert!(relay.replay(&named).is_some());
        if by_startup {
            relay.tx_defaults_changed();
        } else {
            let sql = "SET default_transaction_read_only = on";
            let _ = relay.replay(&call(Protocol::Postgres, sql));
        }
        relay.activate(serving());
        assert_eq!(relay.replay(&named), None);
    }
}

/// A Transaction Manager request holds names, and an RPC or a prepared call has another reply.
#[test]
fn only_the_same_kind_of_request_matches() {
    let sql = |sql: &str| sql.to_owned();
    let request = |text: &str| {
        let (kind, declared, params) = (MssqlKind::Transaction, String::new(), vec![]);
        Call::Mssql { kind, sql: sql(text), declared, params }
    };
    let prepare = Call::Mysql { sql: sql("COMMIT WORK"), params: vec![], execute: false };
    let parse = PgStep { sql: sql("COMMIT WORK"), ..PgStep::default() };
    let run = PgStep { execute: true, ..parse.clone() };
    let cases = [
        (Protocol::Mssql, "BEGIN TRAN", request("begin tran")),
        (Protocol::Mssql, "COMMIT TRAN", request("commit")),
        (Protocol::Mysql, "COMMIT", prepare),
        (Protocol::Postgres, "COMMIT", Call::Postgres { steps: vec![parse, run] }),
    ];
    for (protocol, recorded, live) in cases {
        let replayer = replayer(vec![effect(protocol, recorded)], vec![]);
        assert_eq!(replayer.replay(&live), None, "{live:?}");
    }
}

/// Each of these changes the transaction that the request runs in. Only a recorded one has a reply.
#[test]
fn a_new_change_of_the_transaction_diverges() {
    use Protocol::{Mssql, Mysql, Postgres};
    let cases = [
        (Postgres, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        (Postgres, "set transaction read only;"),
        (Postgres, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY, DEFERRABLE"),
        (Postgres, "SET timezone = 'UTC'; SET TRANSACTION READ ONLY"),
        (Postgres, "ROLLBACK AND CHAIN"),
        (Postgres, "rollback work and chain;"),
        (Postgres, "ROLLBACK TRANSACTION AND /* x */ CHAIN"),
        (Postgres, "ABORT AND CHAIN"),
        (Postgres, "abort work and chain;"),
        (Postgres, "ABORT TRANSACTION AND CHAIN"),
        (Postgres, "ROLLBACK AND CHAIN /*route='/x'*/"),
        (Mysql, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        (Mysql, "SET LOCAL TRANSACTION READ ONLY"),
        (Mysql, "SET /* x */ SESSION TRANSACTION READ WRITE"),
        (Mysql, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        // Django sends both in one call when it connects.
        (Mysql, "SET SQL_AUTO_IS_NULL = 0; SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        (Mssql, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        (Mssql, "SET NOCOUNT ON SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED"),
    ];
    for (protocol, sql) in cases {
        let plain = vec![effect(protocol, "ROLLBACK")];
        let missing = replayer(plain.clone(), vec![]);
        assert_eq!(missing.replay(&call(protocol, sql)), None, "{sql}");
        assert!(missing.divergence().is_some(), "{sql}");
        for support in [false, true] {
            let all = vec![effect(protocol, sql)];
            let (effects, support) = if support { (vec![], all) } else { (all, vec![]) };
            let recorded = replayer(effects, support);
            assert!(recorded.replay(&call(protocol, sql)).is_some(), "{sql}");
            assert!(recorded.divergence().is_none(), "{sql}");
        }
    }
}

/// What a new connection of a driver or a pool sends still gets a reply of its own.
#[test]
fn the_setup_of_a_new_connection_keeps_its_reply() {
    use Protocol::{Mssql, Mysql, Postgres};
    let cases = [
        (Postgres, "SAVEPOINT s"),
        (Postgres, "RELEASE SAVEPOINT s"),
        (Postgres, "ABORT"),
        (Postgres, "ABORT WORK"),
        (Postgres, "ABORT TRANSACTION"),
        (Postgres, "ABORT AND NO CHAIN"),
        (Postgres, "SET default_transaction_isolation = 'serializable'"),
        (Postgres, "ROLLBACK"),
        (Postgres, "ROLLBACK AND NO CHAIN"),
        (Postgres, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        (Mysql, "SET autocommit = 1"),
        (Mysql, "SET SESSION transaction_isolation = 'READ-COMMITTED'"),
        (Mssql, "SET NOCOUNT ON"),
    ];
    for (protocol, sql) in cases {
        let replayer = replayer(vec![], vec![]);
        assert!(replayer.replay(&call(protocol, sql)).is_some(), "{sql}");
        assert!(replayer.divergence().is_none(), "{sql}");
    }
}
