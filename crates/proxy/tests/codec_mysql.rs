//! MySQL framing: packets, the greeting flags, commands, tags, execute parameters, and where a
//! reply ends.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, scripted, start};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder};
use reproit_proxy::{
    Attribution, Command, Mode, MysqlProxy, Packet, Replayed, ReplyCut, Statement, encode_packet,
    execute_params, mysql_command, mysql_packet, placeholder_count, rewrite_greeting, strip_tag,
};
use reproit_record::{Body, Call, Reply};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

#[test]
fn packets_parse_whole_partial_and_oversized() {
    let two = [encode_packet(0, b"\x03select 1"), encode_packet(1, b"")].concat();
    let (first, used) = mysql_packet(&two).unwrap().unwrap();
    assert_eq!((first, used), (Packet { seq: 0, payload: b"\x03select 1".to_vec() }, 13));
    let (second, used) = mysql_packet(&two[13..]).unwrap().unwrap();
    assert_eq!((second, used), (Packet { seq: 1, payload: vec![] }, 4));
    for cut in [0, 3, 4, 12] {
        assert_eq!(mysql_packet(&two[..cut]).unwrap(), None, "{cut} bytes");
    }
    // 16 MiB and more (a split packet) is over the frame limit: record mode fails open.
    assert!(mysql_packet(&[0xFF, 0xFF, 0xFF, 0]).is_err());
}

fn greeting(caps: u32) -> Vec<u8> {
    let c = caps.to_le_bytes();
    let mut p = b"\x0a8.4.3\0\x07\0\0\0abcdefgh\0".to_vec();
    p.extend([c[0], c[1], 255, 2, 0, c[2], c[3], 21]);
    p.extend([0; 10]);
    p.extend(b"ijklmnopqrst\0caching_sha2_password\0");
    p
}

#[test]
fn greeting_loses_tls_and_shape_flags() {
    let (out, caps) = rewrite_greeting(&greeting(0xDFFF_FFFF)).unwrap();
    assert_eq!(caps, 0xDFFF_FFFF);
    // TLS (0x800), compression (0x20), and bits 25 to 27 are gone. Nothing else changes.
    assert_eq!(out, greeting(0xDFFF_FFFF & !0x0E00_0820));
    let mut old = greeting(0xFFFF);
    old[0] = 9;
    assert!(rewrite_greeting(&old).is_err(), "protocol 9");
    assert!(rewrite_greeting(&greeting(0xFFFF)[..20]).is_err(), "no upper flags");
}

#[test]
fn commands_and_tags() {
    let cases: &[(&[u8], Command)] = &[
        (b"\x03select 1", Command::Query),
        (b"\x16select ?", Command::Prepare),
        (b"\x17\x07\0\0\0\0\x01\0\0\0", Command::Execute(7)),
        (b"\x19\x02\0\0\0", Command::Close(2)),
        (b"\x0e", Command::Plain),
        (b"\x02shop", Command::Plain),
        (b"\x1f", Command::Reset),
        (b"\x01", Command::Quit),
    ];
    for (payload, command) in cases {
        assert_eq!(mysql_command(payload).unwrap(), *command, "{payload:?}");
    }
    for unsupported in [&b""[..], b"\x12", b"\x18\x01\0\0\0\0\0x", b"\x11root"] {
        assert!(mysql_command(unsupported).is_err(), "{unsupported:?}");
    }
    let (tag, sql, payload) = strip_tag(b"\x03/*reproit:op1*/ select 1");
    assert_eq!(tag.unwrap().as_str(), "op1");
    assert_eq!((sql.as_str(), payload.unwrap()), ("select 1", b"\x03select 1".to_vec()));
    let (tag, sql, payload) = strip_tag(b"\x16select /*reproit:op2*/ ?");
    assert_eq!((tag.unwrap().as_str(), sql.as_str()), ("op2", "select ?"));
    assert_eq!(payload.unwrap(), b"\x16select ?");
    for untouched in [&b"\x03select 1"[..], b"\x03/*reproit:bad op*/ x", b"\x03\xff/*reproit:a*/"] {
        let (tag, _, payload) = strip_tag(untouched);
        assert!(tag.is_none() && payload.is_none(), "{untouched:?}");
    }
}

#[test]
fn execute_params_decode_types_nulls_and_rebinds() {
    let mut stmt = Statement { sql: "x".into(), param_count: 4, ..Statement::default() };
    // Statement 1, no cursor, iteration 1, NULL bitmap 0b0010, types bound.
    let mut payload = b"\x17\x01\0\0\0\0\x01\0\0\0\x02\x01".to_vec();
    payload.extend([0x08, 0, 0x06, 0, 0xFD, 0, 0x01, 0x80]); // LONGLONG, NULL, VAR_STRING, UTINY
    payload.extend((-5i64).to_le_bytes());
    payload.extend(b"\x03abc\xff");
    let want = vec![
        Some(Body::from_bytes(&(-5i64).to_le_bytes())),
        None,
        Some(Body::Text("abc".into())),
        Some(Body::from_bytes(b"\xff")),
    ];
    assert_eq!(execute_params(&payload, &mut stmt).unwrap(), want);
    // The next execute does not send types: the statement keeps the last ones.
    let mut again = b"\x17\x01\0\0\0\0\x01\0\0\0\x0f\x00".to_vec();
    assert_eq!(execute_params(&again, &mut stmt).unwrap(), vec![None; 4]);
    again[5] = 1; // A cursor.
    assert!(execute_params(&again, &mut stmt).is_err());
    let mut fresh = Statement { param_count: 1, ..Statement::default() };
    assert!(execute_params(b"\x17\x01\0\0\0\0\x01\0\0\0\x00\x00", &mut fresh).is_err());
    assert!(execute_params(&payload[..20], &mut stmt).is_err(), "short");
}

#[test]
fn placeholders_outside_text_and_comments() {
    for (sql, count) in [
        ("SELECT 1", 0),
        ("INSERT INTO t VALUES (?, ?,?)", 3),
        (r#"SELECT '?', "a\"?", `b?`, 'it''s ?', 'é\é?', ?"#, 1),
        ("SELECT ? -- why?\n, ? # no?\n, ? /* ? */ /*! , ? */", 4),
        ("SELECT 5--?, 6/?-?", 3),
        ("SELECT ?, 'open ?", 1),
        ("SELECT ? /* open ?", 1),
        ("SELECT ?, 'open\\", 1),
    ] {
        assert_eq!(placeholder_count(sql), count, "{sql}");
    }
}

#[test]
fn reply_ends() {
    let ok = |status: u8| vec![0, 0, 0, status, 0, 0, 0];
    let eof = |status: u8| vec![0xFE, 0, 0, status, 0];
    let ok_fe = |status: u8| vec![0xFE, 0, 0, status, 0, 0, 0];
    let def = b"\x03def".to_vec();
    let row = b"\x017".to_vec();
    let err = b"\xff\x51\x04#HY000no".to_vec();
    let prep = |cols: u8, params: u8| vec![0, 1, 0, 0, 0, cols, 0, params, 0, 0, 0, 0];
    // (prepare reply, CLIENT_DEPRECATE_EOF, packets): only the last packet ends the reply.
    let cases: Vec<(bool, bool, Vec<Vec<u8>>)> = vec![
        (false, false, vec![ok(2)]),
        (false, false, vec![err.clone()]),
        (false, false, vec![vec![1], def.clone(), eof(2), row.clone(), row.clone(), eof(2)]),
        (false, true, vec![vec![1], def.clone(), row.clone(), ok_fe(2)]),
        (false, true, vec![vec![1], def.clone(), err.clone()]),
        // More results (status 0x08), as from CALL or multi-statements.
        (false, false, vec![ok(0x0A), vec![1], def.clone(), eof(2), eof(0x0A), ok(2)]),
        (false, true, vec![vec![2], def.clone(), def.clone(), ok_fe(0x0A), ok(2)]),
        (true, false, vec![prep(1, 2), def.clone(), def.clone(), eof(2), def.clone(), eof(2)]),
        (true, true, vec![prep(1, 1), def.clone(), def.clone()]),
        (true, false, vec![prep(0, 0)]),
        (true, false, vec![err]),
    ];
    for (prepare, deprecate_eof, packets) in cases {
        let mut cut = ReplyCut::new(prepare, deprecate_eof);
        let ends: Vec<bool> = packets.iter().map(|p| cut.feed(p).unwrap()).collect();
        let want: Vec<bool> = (1..=packets.len()).map(|n| n == packets.len()).collect();
        assert_eq!(ends, want, "{packets:?}");
    }
    let mut cut = ReplyCut::new(false, false);
    assert!(cut.feed(b"\xfbdata.csv").is_err(), "LOAD DATA LOCAL fails open");
    assert!(ReplyCut::new(true, false).feed(&[1, 2]).is_err(), "not a prepare OK");
}

fn handshake_response(caps: u32) -> Vec<u8> {
    let mut payload = caps.to_le_bytes().to_vec();
    payload.extend([0, 0, 0, 1, 45]);
    payload.extend([0; 23]);
    payload.extend(b"root\0\0");
    encode_packet(1, &payload)
}

/// mysql2 sets `CLIENT_QUERY_ATTRIBUTES` although the greeting it got from the proxy lacks it.
/// The server must see only what the app saw, or it sends and expects query attributes that the
/// app does not use, and every query fails.
#[tokio::test]
async fn handshake_flags_the_app_did_not_see_are_masked_before_the_server() {
    let ok = encode_packet(2, &[0, 0, 0, 2, 0, 0, 0]);
    let offered = greeting(0xDFFF_FFFF);
    let base = 0x200 | 0x8000 | 1 << 24;
    let seen_by_server = handshake_response(base);
    let sent = handshake_response(base | 1 << 25 | 1 << 26 | 1 << 27);
    let steps = vec![(vec![], encode_packet(0, &offered)), (seen_by_server.clone(), ok.clone())];
    let (upstream, server) = scripted(steps).await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream, tls: None };
    let (addr, stats) = start(MysqlProxy { mode }, &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    let mut hello = vec![0; 4 + offered.len()];
    app.read_exact(&mut hello).await.unwrap();
    assert_eq!(exchange(&mut app, &sent, &ok).await, ok);
    drop(app);
    let got = server.await.unwrap();
    assert_eq!(got[1], seen_by_server, "the server sees the flags the app saw");
    assert_eq!(stats.snapshot().fail_open, 0, "recording stays on");
}

/// `MariaDB` Connector/C sends `COM_STMT_EXECUTE` in one write with its `COM_STMT_PREPARE`, before
/// it knows the statement ID, and names the statement -1. `MariaDB` Connector/Python does this for
/// each write with parameters.
#[tokio::test]
async fn an_execute_sent_before_its_prepare_reply_is_recorded_and_replayed() {
    let ok = |seq| encode_packet(seq, &[0, 1, 0, 2, 0, 0, 0]);
    let offered = greeting(0xDFFF_FFFF);
    let login = handshake_response(0x200 | 0x8000 | 1 << 24);
    let sql = "INSERT INTO `a?b` VALUES ('it''s ?', ?) -- why?";
    let prepare = |tag: &str| encode_packet(0, format!("\x16{tag}{sql}").as_bytes());
    let mut run = b"\x17\xff\xff\xff\xff\0\x01\0\0\0\0\x01\xfd\0".to_vec();
    run.extend(b"\x03abc");
    // With the real ID the driver leaves out the types, which it has already sent.
    let again =
        |id| encode_packet(0, &[&[0x17, id][..], b"\0\0\0\0\x01\0\0\0\0\0\x03xyz"].concat());
    let run = encode_packet(0, &run);
    // The prepare OK of statement `id` with one parameter, its definition, then the execute OK.
    let prepared = |id| {
        let prepare_ok = encode_packet(1, &[0, id, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        [prepare_ok, encode_packet(2, b"\x03def"), ok(1)].concat()
    };
    let steps = vec![
        (vec![], encode_packet(0, &offered)),
        (login.clone(), ok(2)),
        ([prepare(""), run.clone()].concat(), prepared(7)),
        (again(7), ok(1)),
    ];
    let (upstream, _server) = scripted(steps).await;
    let hub = Arc::new(FakeHub::default());
    let (record, stats) =
        start(MysqlProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let send = [prepare("/*reproit:op1*/ "), run].concat();
    let work = async |addr, id| {
        let mut app = TcpStream::connect(addr).await.unwrap();
        let mut hello = vec![0; 4 + offered.len()];
        app.read_exact(&mut hello).await.unwrap();
        exchange(&mut app, &login, &[0; 11]).await;
        assert_eq!(exchange(&mut app, &send, &prepared(id)).await, prepared(id));
        assert_eq!(exchange(&mut app, &again(id), &ok(1)).await, ok(1));
    };
    work(record, 7).await;
    assert_eq!(stats.snapshot().fail_open, 0, "recording stays on");
    // The SQL has a literal, so its prepare belongs to the op and is not support.
    let runs = |call: &Call| matches!(call, Call::Mysql { execute: true, .. });
    let (executed, others): (Vec<_>, Vec<_>) =
        hub.effects().into_iter().partition(|(_, effect, _)| runs(&effect.call));
    let op1 = Attribution::Op("op1".to_owned().try_into().unwrap());
    for ((attribution, effect, _), value) in executed.iter().zip(["abc", "xyz"]) {
        let params = vec![Some(Body::Text(value.into()))];
        assert_eq!(effect.call, Call::Mysql { sql: sql.into(), params, execute: true });
        assert_eq!(*attribution, op1);
    }
    assert_eq!(executed.len(), 2);
    let others: Vec<_> = others.into_iter().map(|(at, _, support)| (at, support)).collect();
    assert!(others.contains(&(op1, false)), "{others:?}");

    let (replay, stats) = start(MysqlProxy { mode: Mode::Replay }, &FakeHub::replaying(&hub)).await;
    // Replay numbers the statements of a connection itself.
    work(replay, 1).await;
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// Under load a capture holds prepare replies from several connections, so two statements can have
/// the same recorded ID. The second must not take the place of the first.
#[tokio::test]
async fn replay_gives_each_prepared_statement_its_own_id() {
    let hub = Arc::new(FakeHub::default());
    let recorded = |payload: &[u8]| {
        let wire = Body::from_bytes(&encode_packet(1, payload));
        Replayed::Recorded(Reply::Mysql { wire })
    };
    let statements = ["UPDATE a SET n = 1", "UPDATE b SET n = 1"];
    for (rows, sql) in (1..).zip(statements) {
        let call = |execute| Call::Mysql { sql: sql.to_owned(), params: vec![], execute };
        // Status, statement ID 10, no columns, no parameters, a filler, no warnings.
        hub.answer(&call(false), recorded(&[0, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        hub.answer(&call(true), recorded(&[0, rows, 0, 2, 0, 0, 0]));
    }
    let (addr, stats) = start(MysqlProxy { mode: Mode::Replay }, &hub).await;
    let opts = Opts::from_url(&format!("mysql://root@{addr}/shop?prefer_socket=false")).unwrap();
    // With both limits set, the driver does not ask the server for them.
    let opts = OptsBuilder::from_opts(opts).max_allowed_packet(Some(1 << 20));
    let mut conn = Conn::new(opts.wait_timeout(Some(60))).await.unwrap();
    let first = conn.prep(statements[0]).await.unwrap();
    let second = conn.prep(statements[1]).await.unwrap();
    for (rows, statement) in [(1, &first), (2, &second), (1, &first)] {
        conn.exec_drop(statement, ()).await.unwrap();
        assert_eq!(conn.affected_rows(), rows, "the reply of the statement that ran");
    }
    // A close of one leaves the other.
    conn.close(second).await.unwrap();
    conn.exec_drop(&first, ()).await.unwrap();
    assert_eq!(stats.snapshot().divergent_replies, 0);
}
