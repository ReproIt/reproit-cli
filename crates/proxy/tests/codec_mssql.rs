//! TDS framing for SQL Server: packets and messages, PRELOGIN, LOGIN7, requests and their tags,
//! and the answer tokens. Malformed input is an error, never a panic.

mod mssql_wire;

use mssql_wire::*;
use reproit_proxy::mssql_answer::{Context, encode_answer};
use reproit_proxy::mssql_codec::{
    ATTENTION, BULK_LOAD, ENCRYPT_NOT_SUP, LOGIN7, Login7, LoginOutcome, PRELOGIN, Prelogin,
    RESPONSE, RPC, SQL_BATCH, TRANSACTION_MANAGER, encode_message, ends_with_attention,
    login_outcome, mssql_message,
};
use reproit_proxy::mssql_request::{parse_request, strip_mssql_tag};
use reproit_proxy::mssql_tokens::{DONE_ATTN, RecordedLogin, done, login_reply, recorded_login};
use reproit_proxy::{MAX_FRAME_BYTES, ProxyError};
use reproit_record::{Answer, Body, Call, MssqlCell, MssqlKind, MssqlType};

#[test]
fn prelogin_roundtrips_and_reads_encryption_and_mars() {
    let bytes = prelogin(0, 1);
    let (msg, used) = mssql_message(&bytes).unwrap().unwrap();
    assert_eq!((msg.kind, used), (PRELOGIN, bytes.len()));
    let mut pre = Prelogin::parse(&msg.payload).unwrap();
    assert_eq!((pre.encryption(), pre.wants_mars()), (Some(0), true));
    assert_eq!(Prelogin::parse(&pre.encode()).unwrap(), pre);
    pre.set_encryption(ENCRYPT_NOT_SUP);
    pre.clear_mars();
    assert_eq!((pre.encryption(), pre.wants_mars()), (Some(2), false));
    let reply = Prelogin::replay_response();
    assert_eq!((reply.encryption(), reply.wants_mars()), (Some(2), false));
}

#[test]
fn prelogin_with_a_bad_offset_or_no_end_is_malformed() {
    assert!(Prelogin::parse(&[]).is_err());
    assert!(Prelogin::parse(&[1, 0, 9, 0, 1]).is_err(), "no terminator");
    assert!(Prelogin::parse(&[1, 0xFF, 0, 0, 1, 0xFF, 2]).is_err(), "offset out of range");
    let many: Vec<u8> = (0..40).flat_map(|_| [9u8, 0, 0, 0, 0]).collect();
    assert!(Prelogin::parse(&many).is_err(), "too many options");
}

#[test]
fn messages_span_packets_and_wait_for_the_end() {
    let payload: Vec<u8> = (0..2000u32).map(|n| u8::try_from(n % 251).unwrap()).collect();
    let bytes = encode_message(SQL_BATCH, &payload, 512, 0x08);
    assert!(bytes.len() >= 2000 + 8 * 4, "several packets");
    let (msg, used) = mssql_message(&bytes).unwrap().unwrap();
    assert_eq!(
        (msg.payload, used, msg.packet_len, msg.reset_bits),
        (payload, bytes.len(), 512, 0x08)
    );
    for cut in [0, 7, 8, 100, 511, 512, bytes.len() - 1] {
        assert_eq!(mssql_message(&bytes[..cut]).unwrap(), None, "{cut}");
    }
    let empty = encode_message(ATTENTION, &[], 4096, 0);
    assert_eq!(mssql_message(&empty).unwrap().unwrap().0.payload, Vec::<u8>::new());
}

#[test]
fn a_message_over_the_cap_is_refused_before_it_is_complete() {
    let mut head = vec![SQL_BATCH, 0, 0xFF, 0xFF, 0, 0, 1, 0];
    let mut bytes = Vec::new();
    // Packets of 65535 bytes, without the end flag, until the payload passes the limit.
    for _ in 0..=(MAX_FRAME_BYTES / 65_527 + 1) {
        head[6] = head[6].wrapping_add(1);
        bytes.extend(&head);
        bytes.extend(vec![0u8; 65_527]);
    }
    assert!(matches!(mssql_message(&bytes), Err(ProxyError::TooLarge { .. })));
}

#[test]
fn malformed_unknown_mars_and_bulk_load_are_errors_with_reasons() {
    let err = |bytes: &[u8]| mssql_message(bytes).unwrap_err().to_string();
    assert!(err(&[1, 1, 0, 7, 0, 0, 1, 0]).contains("length"), "length under the header");
    // The first packet has no end flag, so a packet of another type follows it.
    let first = [SQL_BATCH, 0, 0, 8, 0, 0, 1, 0, RPC, 1, 0, 8, 0, 0, 2, 0];
    assert!(err(&first).contains("changed"));
    assert!(err(&[0x53, 0, 0, 8, 0, 0, 0, 0]).contains("MARS"));
    assert!(err(&[BULK_LOAD, 1, 0, 8, 0, 0, 1, 0]).contains("bulk load"));
    assert!(err(&[0x16, 3, 1, 0, 0x30, 0, 0, 0]).contains("TLS"));
    assert!(err(&[0x77, 1, 0, 8, 0, 0, 1, 0]).contains("packet type"));
    assert!(err(&[SQL_BATCH, 3, 0, 8, 0, 0, 1, 0]).contains("cancelled"));
}

#[test]
fn no_input_makes_the_parsers_panic() {
    let seeds = [
        prelogin(0, 0),
        encode_message(LOGIN7, &login7("sa", "pw", "shop", |_| {}), 4096, 0),
        encode_message(SQL_BATCH, &batch_payload("select 1"), 4096, 0),
        encode_message(
            RPC,
            &sp_executesql("select @p0", "@p0 int", &[param("@p0", 0, &[0x26, 4], &int4(1))]),
            4096,
            0,
        ),
    ];
    for seed in seeds {
        for cut in 0..seed.len() {
            let _ = mssql_message(&seed[..cut]);
        }
        for at in 0..seed.len() {
            for byte in [0u8, 0xFF, 0x80, 7] {
                let mut bytes = seed.clone();
                bytes[at] = byte;
                if let Ok(Some((msg, _))) = mssql_message(&bytes) {
                    let _ = Prelogin::parse(&msg.payload);
                    let _ = Login7::parse(&msg.payload);
                    let _ = parse_request(msg.kind, &msg.payload);
                    let _ = login_outcome(&msg.payload);
                }
            }
        }
    }
}

#[test]
fn login7_keeps_no_credential_and_flags_multi_round_logins() {
    let payload = login7("sa-user", "Sup3r-secret", "shop", |_| {});
    let login = Login7::parse(&payload).unwrap();
    assert_eq!(
        (login.tds_version, login.packet_size, login.database.as_str()),
        (0x7400_0004, 8000, "shop")
    );
    assert!(!login.multi_round);
    let shown = format!("{login:?}");
    assert!(!shown.contains("sa-user") && !shown.contains("secret"), "{shown}");
    // SSPI: a non-zero length at ibSSPI/cbSSPI.
    let sspi = login7("", "", "", |p| p[80..82].copy_from_slice(&5u16.to_le_bytes()));
    assert!(Login7::parse(&sspi).unwrap().multi_round);
    let integrated = login7("", "", "", |p| p[25] |= 0x80);
    assert!(Login7::parse(&integrated).unwrap().multi_round);
    // A feature extension with federated authentication (feature 2).
    let fed = login7("", "", "", |p| {
        let at = u32::try_from(p.len() + 4).unwrap();
        p[27] |= 0x10;
        let field = u16::try_from(p.len()).unwrap();
        p[56..58].copy_from_slice(&field.to_le_bytes());
        p.extend(at.to_le_bytes());
        p.extend([2, 1, 0, 0, 0, 7, 0xFF]);
    });
    assert!(Login7::parse(&fed).unwrap().multi_round);
    assert!(Login7::parse(&payload[..90]).is_err());
    let wild = login7("", "", "", |p| {
        p[27] |= 0x10;
        p[56..58].copy_from_slice(&60000u16.to_le_bytes());
    });
    assert!(Login7::parse(&wild).is_err(), "an extension offset outside the message");
}

#[test]
fn sqlbatch_becomes_a_call_without_the_descriptor_and_the_tag() {
    let plain = parse_request(SQL_BATCH, &batch_payload("SELECT 1")).unwrap();
    let call = Call::Mssql {
        kind: MssqlKind::Batch,
        sql: "SELECT 1".into(),
        declared: String::new(),
        params: vec![],
    };
    assert_eq!((plain.call.clone(), plain.tag, plain.rewritten), (call.clone(), None, None));
    let with_txn = [all_headers(0xAB_CD), utf16("SELECT 1")].concat();
    assert_eq!(parse_request(SQL_BATCH, &with_txn).unwrap().call.key(), call.key());
    for tagged in
        ["/*reproit:op7*/ SELECT 1", "/* reproit:op=op7 */ SELECT 1", "/*reproit:op7*/SELECT 1"]
    {
        let req = parse_request(SQL_BATCH, &batch_payload(tagged)).unwrap();
        assert_eq!(req.tag.as_ref().map(ToString::to_string), Some("op7".to_owned()), "{tagged}");
        assert_eq!(req.call.key(), call.key(), "{tagged}");
        let again = parse_request(SQL_BATCH, &req.rewritten.unwrap()).unwrap();
        assert_eq!((again.call.key(), again.tag), (call.key(), None));
    }
    assert_eq!(strip_mssql_tag("/*reproit:bad id*/ x").0, None);
    assert_eq!(strip_mssql_tag("/* hint */ SELECT /*reproit:o1*/ 1").1, "/* hint */ SELECT 1");
    assert!(parse_request(SQL_BATCH, &[22, 0, 0, 0]).is_err(), "headers over the payload");
    assert!(parse_request(SQL_BATCH, &[1, 0, 0, 0]).is_err(), "headers under 4");
}

#[test]
fn sp_executesql_keeps_statement_declaration_and_params_in_the_key() {
    let p0 = param("@p0", 0, &[0x26, 4], &int4(7));
    let p1 = param("@p1", 0, &NVARCHAR_INFO, &nvarchar("ann"));
    let payload = sp_executesql(
        "/*reproit:opA*/ SELECT * FROM t WHERE a = @p0 AND b = @p1",
        "@p0 int,@p1 nvarchar(32)",
        &[p0.clone(), p1.clone()],
    );
    let req = parse_request(RPC, &payload).unwrap();
    let Call::Mssql { kind, sql, declared, params } = &req.call else { panic!("{:?}", req.call) };
    assert_eq!(*kind, MssqlKind::Executesql);
    assert_eq!(sql, "SELECT * FROM t WHERE a = @p0 AND b = @p1");
    assert_eq!(declared, "@p0 int,@p1 nvarchar(32)");
    assert_eq!((params.len(), params[0].name.as_str()), (2, "@p0"));
    assert_eq!(params[1].value, Some(Body::Text("ann".into())), "text, so redaction sees it");
    assert_eq!(req.tag.as_ref().map(ToString::to_string), Some("opA".to_owned()));
    // The rewritten RPC parses to the same call and the rest of the bytes are untouched.
    let rewritten = req.rewritten.clone().unwrap();
    let again = parse_request(RPC, &rewritten).unwrap();
    assert_eq!((&again.call, again.tag), (&req.call, None));
    assert!(rewritten.ends_with(&p1) && rewritten.len() < payload.len());
    let other = sp_executesql(
        "SELECT * FROM t WHERE a = @p0 AND b = @p1",
        "@p0 int,@p1 nvarchar(32)",
        &[param("@p0", 0, &[0x26, 4], &int4(8)), p1],
    );
    assert_ne!(parse_request(RPC, &other).unwrap().call.key(), req.call.key());
}

#[test]
fn sp_executesql_with_a_max_statement_and_a_null_param() {
    let long = format!("/*reproit:opB*/ SELECT '{}'", "x".repeat(6000));
    let mut payload = all_headers(0);
    payload.extend([0xFF, 0xFF, 10, 0, 0, 0]);
    payload.extend(param("", 0, &NVARCHAR_MAX_INFO, &nvarchar_plp(&long)));
    payload.extend(param("@n", 1, &[0x26, 4], &[0]));
    let req = parse_request(RPC, &payload).unwrap();
    let Call::Mssql { sql, declared, params, .. } = &req.call else { panic!() };
    assert_eq!((sql.len(), declared.as_str()), (6009, ""));
    assert_eq!((params.len(), &params[0].value), (1, &None));
    let again = parse_request(RPC, &req.rewritten.unwrap()).unwrap();
    assert_eq!(again.call, req.call);
}

#[test]
fn other_rpcs_are_named_procedures_or_not_followed() {
    let mut named = all_headers(0);
    let name = "dbo.GetOrder";
    named.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
    named.extend(utf16(name));
    named.extend([0, 0]);
    named.extend(param("@id", 0, &[0x26, 4], &int4(3)));
    let req = parse_request(RPC, &named).unwrap();
    let Call::Mssql { kind, sql, params, .. } = &req.call else { panic!() };
    assert_eq!((*kind, sql.as_str(), params.len()), (MssqlKind::Rpc, name, 1));
    assert!(req.call.key().as_str().starts_with("mssql:exec:"));
    for (id, why) in [(11u16, "sp_prepare"), (13, "sp_prepexec"), (12, "sp_execute")] {
        let mut p = all_headers(0);
        p.extend([0xFF, 0xFF]);
        p.extend(id.to_le_bytes());
        p.extend([0, 0]);
        assert!(parse_request(RPC, &p).is_err(), "{why}");
    }
    let mut batched = sp_executesql("select 1", "", &[]);
    batched.extend([0x80, 0xFF, 0xFF, 10, 0, 0, 0]);
    assert!(parse_request(RPC, &batched).is_err(), "two RPCs in one message");
    let mut tvp = all_headers(0);
    tvp.extend([0xFF, 0xFF, 10, 0, 0, 0]);
    tvp.extend(param("", 0, &[0xF3], &[]));
    assert!(parse_request(RPC, &tvp).is_err(), "table-valued parameter");
}

#[test]
fn transaction_manager_requests() {
    let tm =
        |body: &[u8]| parse_request(TRANSACTION_MANAGER, &[all_headers(0), body.to_vec()].concat());
    let sql = |body: &[u8]| match tm(body).unwrap().call {
        Call::Mssql { kind: MssqlKind::Transaction, sql, .. } => sql,
        other => panic!("{other:?}"),
    };
    assert_eq!(sql(&[5, 0, 2, 0, 0]), "begin isolation 2");
    assert_eq!(sql(&[5, 0, 0, 0, 0]), "begin");
    assert_eq!(sql(&[7, 0, 0, 0]), "commit");
    assert_eq!(sql(&[8, 0, 3, b's', 0, b'p', 0, b'1', 0, 0]), "rollback sp1");
    assert_eq!(sql(&[9, 0, 1, b'a', 0]), "save a");
    assert!(tm(&[7, 0, 0, 1]).is_err(), "commit that begins another");
    assert!(tm(&[6, 0]).is_err(), "promote");
    assert!(tm(&[5, 0]).is_err(), "cut off");
}

#[test]
fn replies_attention_and_login_outcomes() {
    let ack = login_reply("shop", 8000, 0x7400_0004);
    assert_eq!(login_outcome(&ack), LoginOutcome::Accepted);
    assert_eq!(recorded_login(&ack).packet_size, Some(8000));
    let refused =
        [reproit_proxy::mssql_tokens::error(18456, "Login failed"), done(2, 0, 0)].concat();
    assert_eq!(login_outcome(&refused), LoginOutcome::Refused);
    assert_eq!(login_outcome(&[0xED, 1, 0, 9]), LoginOutcome::Continues);
    assert_eq!(login_outcome(&[]), LoginOutcome::Continues);
    assert!(ends_with_attention(&[&[1, 2, 3][..], &done(DONE_ATTN, 0, 0)].concat()));
    assert!(!ends_with_attention(&done(0x10, 0, 3)) && !ends_with_attention(&[0xFD]));
    assert!(mssql_message(&encode_message(RESPONSE, &ack, 512, 0)).unwrap().is_some());
}

#[test]
fn answers_encode_to_tokens() {
    let rows = Answer::MssqlRows {
        columns: vec!["id".into(), "name".into()],
        types: vec![MssqlType::Int, MssqlType::Nvarchar],
        rows: vec![
            vec![MssqlCell::Int(5), MssqlCell::Text("ab".into())],
            vec![MssqlCell::Null, MssqlCell::Null],
        ],
    };
    let tokens =
        encode_answer(&rows, &Context { verb: None, txn: 0, rpc: false, column_encryption: false })
            .unwrap();
    assert_eq!(tokens[0], 0x81);
    assert_eq!(&tokens[1..3], &[2, 0]);
    let first_row = tokens.iter().position(|b| *b == 0xD1).unwrap();
    assert_eq!(&tokens[first_row + 1..first_row + 6], &[4, 5, 0, 0, 0]);
    assert_eq!(&tokens[first_row + 6..first_row + 12], &[4, 0, b'a', 0, b'b', 0]);
    let tail = &tokens[tokens.len() - 13..];
    assert_eq!((tail[0], u64::from_le_bytes(tail[5..13].try_into().unwrap())), (0xFD, 2));
    let error = Answer::MssqlError { number: 2627, message: "dup".into() };
    let tokens = encode_answer(
        &error,
        &Context { verb: None, txn: 0, rpc: false, column_encryption: false },
    )
    .unwrap();
    assert_eq!((tokens[0], &tokens[3..7]), (0xAA, &2627u32.to_le_bytes()[..]));
    assert_eq!(tokens[tokens.len() - 13], 0xFD);
    let ok = Answer::MssqlOk { affected_rows: 3 };
    assert_eq!(
        encode_answer(&ok, &Context { verb: None, txn: 0, rpc: false, column_encryption: false })
            .unwrap(),
        done(0x10, 0, 3)
    );
    // A begin answer hands out the transaction descriptor.
    let begin = encode_answer(
        &ok,
        &Context { verb: Some("begin"), txn: 9, rpc: false, column_encryption: false },
    )
    .unwrap();
    assert_eq!((begin[0], begin[3]), (0xE3, 8));
    assert!(encode_answer(&Answer::Publish { ack: true }, &Context::default()).is_none());
}

#[test]
fn an_rpc_answer_ends_with_a_return_status_and_doneproc() {
    let ok = Answer::MssqlOk { affected_rows: 3 };
    let rpc = Context { rpc: true, ..Context::default() };
    let out = encode_answer(&ok, &rpc).unwrap();
    assert_eq!(out[0], 0xFF, "DONEINPROC carries the row count");
    assert_eq!(out[1] & 0x01, 0x01, "and says that more tokens follow");
    assert_eq!(&out[13..18], &[0x79, 0, 0, 0, 0]);
    assert_eq!(out[18], 0xFE);
    let failed = Answer::MssqlError { number: 2627, message: "x".into() };
    let out = encode_answer(&failed, &rpc).unwrap();
    assert_eq!(out[out.len() - 13], 0xFE);
    assert_eq!(out[out.len() - 12] & 0x02, 0x02);
}

#[test]
fn an_acknowledged_column_encryption_adds_a_key_table_count() {
    let mut reply = login_reply("shop", 8000, 0x7400_0004);
    let done_at = reply.len() - 13;
    // FEATUREEXTACK: data classification (9) first, then column encryption (4), then the end.
    let ack = [0xAE, 9, 2, 0, 0, 0, 2, 1, 4, 1, 0, 0, 0, 1, 0xFF];
    reply.splice(done_at..done_at, ack);
    let found = recorded_login(&reply);
    assert_eq!((found.packet_size, found.column_encryption), (Some(8000), true));
    assert!(!recorded_login(&login_reply("shop", 8000, 0x7400_0004)).column_encryption);
    assert_eq!(
        recorded_login(&[0xAE, 9]),
        RecordedLogin::default(),
        "an entry with no length ends it"
    );
    assert_eq!(recorded_login(&[0xE3, 0xFF, 0xFF]), RecordedLogin::default());
    let rows = Answer::MssqlRows {
        columns: vec!["a".into()],
        types: vec![MssqlType::Int],
        rows: vec![vec![MssqlCell::Int(1)]],
    };
    let plain = Context::default();
    let keyed = Context { column_encryption: true, ..Context::default() };
    let before = encode_answer(&rows, &plain).unwrap();
    let after = encode_answer(&rows, &keyed).unwrap();
    assert_eq!(&after[..3], &before[..3]);
    assert_eq!(&after[3..5], &[0, 0], "the count of keys");
    assert_eq!(after[5..], before[3..]);
}

/// The exact TDS bytes of the GUID, decimal, and `datetime2` columns, and of their NULLs.
#[test]
fn guid_decimal_and_datetime2_answers_encode_to_exact_tds_bytes() {
    let guid = [
        0x3f, 0x25, 0x04, 0xe0, 0x4f, 0x89, 0x11, 0xd3, 0x9a, 0x0c, 0x03, 0x05, 0xe8, 0x2c, 0x33,
        0x01,
    ];
    let types = vec![
        MssqlType::Uniqueidentifier,
        MssqlType::Decimal { precision: 38, scale: 2 },
        MssqlType::Decimal { precision: 9, scale: 1 },
        MssqlType::Datetime2,
    ];
    let answer = Answer::MssqlRows {
        columns: ["g", "d", "s", "t"].map(String::from).to_vec(),
        types,
        rows: vec![
            vec![
                MssqlCell::Guid(guid),
                MssqlCell::Decimal { negative: true, magnitude: 1250 },
                MssqlCell::Decimal { negative: false, magnitude: 255 },
                // 2024-05-01 is 739_006 days after 0001-01-01, and 12:34:56.1234567 is these ticks.
                MssqlCell::Datetime2 { days: 739_006, ticks: 452_961_234_567 },
            ],
            vec![MssqlCell::Null, MssqlCell::Null, MssqlCell::Null, MssqlCell::Null],
        ],
    };
    let context = Context { verb: None, txn: 0, rpc: false, column_encryption: false };
    let tokens = encode_answer(&answer, &context).unwrap();
    let name = |c: u8| [1, c, 0];
    let head: Vec<u8> = [
        &[0x81, 4, 0][..],
        &[0, 0, 0, 0, 9, 0, 0x24, 16][..],
        &name(b'g'),
        &[0, 0, 0, 0, 9, 0, 0x6A, 17, 38, 2][..],
        &name(b'd'),
        &[0, 0, 0, 0, 9, 0, 0x6A, 5, 9, 1][..],
        &name(b's'),
        &[0, 0, 0, 0, 9, 0, 0x2A, 7][..],
        &name(b't'),
    ]
    .concat();
    assert_eq!(&tokens[..head.len()], &head[..]);
    let mut row = vec![0xD1, 16];
    row.extend([0xe0, 0x04, 0x25, 0x3f, 0x89, 0x4f, 0xd3, 0x11]);
    row.extend([0x9a, 0x0c, 0x03, 0x05, 0xe8, 0x2c, 0x33, 0x01]);
    row.extend([17, 0, 0xE2, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    row.extend([5, 1, 0xFF, 0, 0, 0]);
    // Ticks 452_961_234_567 are checked below as 5 LE bytes, then 3 day bytes.
    let ticks = 452_961_234_567u64.to_le_bytes();
    row.push(8);
    row.extend(&ticks[..5]);
    row.extend(&739_006u32.to_le_bytes()[..3]);
    row.extend([0xD1, 0, 0, 0, 0]);
    let at = head.len();
    assert_eq!(&tokens[at..at + row.len()], &row[..]);
}

/// A `date` column is DATENTYPE with no scale, and a value is 3 bytes of days since 0001-01-01.
#[test]
fn date_answers_encode_to_exact_tds_bytes() {
    let answer = Answer::MssqlRows {
        columns: vec!["d".to_owned()],
        types: vec![MssqlType::Date],
        rows: vec![vec![MssqlCell::Date { days: 739_006 }], vec![MssqlCell::Null]],
    };
    let context = Context { verb: None, txn: 0, rpc: false, column_encryption: false };
    let tokens = encode_answer(&answer, &context).unwrap();
    let head = [0x81, 1, 0, 0, 0, 0, 0, 9, 0, 0x28, 1, b'd', 0];
    assert_eq!(&tokens[..head.len()], &head[..]);
    let days = 739_006u32.to_le_bytes();
    let rows = [0xD1, 3, days[0], days[1], days[2], 0xD1, 0];
    assert_eq!(&tokens[head.len()..head.len() + rows.len()], &rows[..]);
}

/// The bytes of an `nvarchar(max)` cell: the total length, one chunk, and the terminator.
fn plp(text: &str) -> Vec<u8> {
    let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = (data.len() as u64).to_le_bytes().to_vec();
    if !data.is_empty() {
        out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        out.extend(data);
    }
    out.extend([0; 4]);
    out
}

#[test]
fn every_cell_of_a_column_with_a_long_text_is_framed_as_max() {
    let text = |s: &str| MssqlCell::Text(s.to_owned());
    // 4,000 UTF-16 units still fit `nvarchar(4000)`, and one more does not.
    let (long, full) = ("x".repeat(4001), "y".repeat(4000));
    let answer = Answer::MssqlRows {
        columns: ["l", "s"].map(String::from).to_vec(),
        types: vec![MssqlType::Nvarchar; 2],
        rows: vec![
            vec![text(&long), text(&full)],
            vec![text("ab"), text("c")],
            vec![text(""), text("")],
            vec![MssqlCell::Null, MssqlCell::Null],
        ],
    };
    let tokens = encode_answer(&answer, &Context::default()).unwrap();
    // The maximum length of each column in `COLMETADATA`.
    assert_eq!((&tokens[10..12], &tokens[27..29]), (&[0xFF, 0xFF][..], &8000u16.to_le_bytes()[..]));
    let full: Vec<u8> = full.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let rows = [
        &[0xD1][..],
        &plp(&long),
        &8000u16.to_le_bytes(),
        &full,
        &[0xD1],
        &plp("ab"),
        &[2, 0, b'c', 0],
        &[0xD1],
        &plp(""),
        &[0, 0],
        &[0xD1],
        &[0xFF; 8],
        &[0xFF; 2],
        &[0xFD],
    ]
    .concat();
    assert!(tokens[37..].starts_with(&rows), "rows are not framed per column");
}
