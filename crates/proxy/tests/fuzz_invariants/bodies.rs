//! What is inside a frame. A body with known fields must give those fields, and a body that ends
//! early must be an error, because a capture of half a request replays as another request.

use bson::oid::ObjectId;
use bson::raw::{RawArrayBuf, RawDocumentBuf, cstr};
use bson::rawdoc;
use reproit_proxy::kafka_codec::{Put, RequestHeader};
use reproit_proxy::kafka_meta::{
    cap_api_versions, parse_metadata_topics, rewrite_metadata, synth_api_versions, synth_metadata,
};
use reproit_proxy::kafka_produce::{
    ProduceRequest, RecordTag, encode_produce_response, parse_produce, parse_produce_response,
    record_tag,
};
use reproit_proxy::mongo_bson::{mask_object_ids, raw, without};
use reproit_proxy::mongo_wire::{
    Header, OP_MSG, OP_REPLY, comment_tag, encode_op_msg, encode_reply, parse_op_msg, read_command,
    reply_doc,
};
use reproit_proxy::mssql_codec::{
    Login7, LoginOutcome, Prelogin, RPC, ends_with_attention, login_outcome,
};
use reproit_proxy::mssql_request::parse_request;
use reproit_proxy::mssql_tokens::{done, login_reply, recorded_login};
use reproit_proxy::{
    Command, FrontendMsg, PgFrame, ReplyCut, Statement, Trip, TxStatement, encode_packet,
    execute_params, mysql_command, mysql_packet, parse_frontend, parse_headers, placeholder_count,
    rewrite_greeting, schema_answer, session_set, strip_tag, subject_matches,
};
use reproit_proxy::{amqp_codec, clean_headers};
use reproit_record::{Body, Call, KafkaRecord, MssqlKind};

use crate::dst::Rng;
use crate::frames::{blob, cuts, mutate};
use crate::mssql_wire::{
    NVARCHAR_INFO, NVARCHAR_MAX_INFO, all_headers, int4, login7, nvarchar, nvarchar_plp, param,
};
use crate::sql::op_id;

/// Every strict prefix of `body` is an error, except at the lengths in `whole`, where one part
/// of the body ends and the next has not started.
fn prefixes_fail(
    rng: &mut Rng,
    name: &str,
    body: &[u8],
    whole: &[usize],
    ok: impl Fn(&[u8]) -> bool,
) {
    assert!(ok(body), "{name}: {body:?}");
    for cut in cuts(rng, body.len()).into_iter().filter(|cut| !whole.contains(cut)) {
        assert!(!ok(&body[..cut]), "{name}: {cut} bytes of {body:?}");
    }
}

pub fn check(rng: &mut Rng) {
    postgres(rng);
    mysql(rng);
    mysql_reply_end(rng);
    mongo(rng);
    mssql(rng);
    mssql_login(rng);
    kafka(rng);
    kafka_meta(rng);
    amqp(rng);
    nats(rng);
}

fn be16(n: usize) -> [u8; 2] {
    u16::try_from(n).unwrap().to_be_bytes()
}

fn be32(n: usize) -> [u8; 4] {
    u32::try_from(n).unwrap().to_be_bytes()
}

/// A client message of the query phase, and what it must parse to.
fn pg_message(rng: &mut Rng) -> (PgFrame, FrontendMsg) {
    let name = rng.pick(&["", "s1", "é"]).to_string();
    let named = |first: &[u8]| [first, name.as_bytes(), b"\0"].concat();
    let sql = "SELECT $1".to_owned();
    let (tag, body, msg) = match rng.below(8) {
        0 => (b'Q', format!("{sql}\0").into_bytes(), FrontendMsg::Query { sql }),
        1 => {
            let count = rng.between(0, 3);
            let rest = [&be16(count)[..], &rng.bytes(4 * count)].concat();
            let body = [name.as_bytes(), b"\0", sql.as_bytes(), b"\0", &rest].concat();
            (b'P', body, FrontendMsg::Parse { name, sql, rest })
        }
        2 | 3 => {
            let params: Vec<_> =
                (0..rng.between(0, 3)).map(|_| rng.chance(80).then(|| blob(rng))).collect();
            let binary: Vec<bool> = (0..rng.between(0, 2)).map(|_| rng.chance(50)).collect();
            let mut body = named(b"p\0");
            body.extend([0, 1, 0, 1]);
            body.extend(be16(params.len()));
            for value in &params {
                body.extend(value.as_ref().map_or([0xFF; 4], |value| be32(value.len())));
                body.extend(value.iter().flatten());
            }
            body.extend(be16(binary.len()));
            body.extend(binary.iter().flat_map(|b| [0, u8::from(*b)]));
            (b'B', body, FrontendMsg::Bind { portal: "p".into(), statement: name, params, binary })
        }
        4 => (b'D', named(b"S"), FrontendMsg::Describe { kind: b'S', name }),
        5 => (b'E', [&named(b"")[..], &[0; 4]].concat(), FrontendMsg::Execute { portal: name }),
        6 => (b'C', named(b"P"), FrontendMsg::Close { kind: b'P', name }),
        _ => (b'S', vec![], FrontendMsg::Sync),
    };
    (PgFrame { tag, body }, msg)
}

fn postgres(rng: &mut Rng) {
    let mut trip = Trip::default();
    for _ in 0..rng.between(1, 8) {
        let (frame, expected) = pg_message(rng);
        let parse = |body: &[u8]| parse_frontend(&PgFrame { tag: frame.tag, body: body.to_vec() });
        assert_eq!(parse(&frame.body).unwrap(), expected);
        prefixes_fail(rng, "postgres", &frame.body, &[], |body| parse(body).is_ok());
        // The server refuses such a message. The proxy must not send on a shorter one.
        assert!(parse(&[&frame.body[..], b"x"].concat()).is_err(), "bytes after {expected:?}");
        for mut msg in [Ok(expected), parse(&mutate(rng, &frame.body))].into_iter().flatten() {
            let _ = trip.feed(&mut msg);
            let _ = trip.param_types("s1");
        }
    }
    let call = trip.finish().call;
    let _ = (TxStatement::of(&call), session_set(&call), schema_answer(&call, "s"));
}

/// The payload of an execute, its statement, and its parameters.
fn mysql_execute(rng: &mut Rng) -> (Vec<u8>, Statement, Vec<Option<Body>>) {
    let count = rng.between(0, 10);
    let (mut nulls, mut types, mut data) = (vec![0u8; count.div_ceil(8)], vec![], vec![]);
    let mut values = Vec::new();
    for i in 0..count {
        let (kind, value) = match rng.below(5) {
            0 => (0x08, rng.bytes(8)),
            1 => (0x01, rng.bytes(1)),
            2 => (0x07, rng.bytes(4)),
            3 => (0xFD, rng.text("ab", 300).into_bytes()),
            _ => (0xFD, blob(rng)),
        };
        types.push([kind, 0]);
        if rng.chance(20) {
            nulls[i / 8] |= 1 << (i % 8);
            values.push(None);
            continue;
        }
        match kind {
            0x07 => data.push(4),
            0xFD if value.len() > 250 => data.extend([0xFC, 44, 1]),
            0xFD => data.push(u8::try_from(value.len()).unwrap()),
            _ => {}
        }
        values.push(Some(Body::from_bytes(&value)));
        data.extend(value);
    }
    let bound: &[u8] = if count > 0 { &[1] } else { &[] };
    let head = [0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0];
    let payload = [&head, &nulls[..], bound, types.as_flattened(), &data].concat();
    let param_count = u16::try_from(count).unwrap();
    (payload, Statement { param_count, ..Statement::default() }, values)
}

fn mysql(rng: &mut Rng) {
    let (payload, stmt, values) = mysql_execute(rng);
    assert_eq!(mysql_command(&payload).unwrap(), Command::Execute(1));
    assert_eq!(execute_params(&payload, &mut stmt.clone()).unwrap(), values);
    prefixes_fail(rng, "execute", &payload, &[], |p| execute_params(p, &mut stmt.clone()).is_ok());
    let changed = mutate(rng, &payload);
    let _ = (execute_params(&changed, &mut stmt.clone()), mysql_command(&changed));
    let sql = String::from_utf8_lossy(&changed).into_owned();
    let _ = (strip_tag(&changed), placeholder_count(&sql), TxStatement::of_sql(&sql));
    let greeting =
        [&b"\x0a8.4\0"[..], &[1; 13], &[0xFF, 0xF7, 255, 2, 0, 0xFF, 0xDF], &[0; 20]].concat();
    prefixes_fail(rng, "greeting", &greeting[..25], &[], |p| rewrite_greeting(p).is_ok());
    let _ = rewrite_greeting(&mutate(rng, &greeting));
}

/// The packets of one reply: a prepare, or statements with OK, ERR, or rows.
pub fn mysql_reply(rng: &mut Rng, prepare: bool, deprecate_eof: bool) -> Vec<Vec<u8>> {
    let eof = |more: bool| vec![0xFE, 0, 0, if more { 8 } else { 2 }, 0];
    let error = b"\xff\x51\x04#HY000no".to_vec();
    let mut out = Vec::new();
    if prepare {
        let (columns, params) = (rng.between(0, 2), rng.between(0, 2));
        out.push(
            [0, 7, 0, 0, 0, columns.to_le_bytes()[0], 0, params.to_le_bytes()[0], 0, 0, 0, 0]
                .to_vec(),
        );
        for count in [columns, params] {
            out.extend((0..count).map(|_| b"\x03def".to_vec()));
            out.extend((count > 0 && !deprecate_eof).then(|| eof(false)));
        }
        return out;
    }
    loop {
        let more = rng.chance(30);
        match rng.below(4) {
            0 => {
                out.push(error);
                return out;
            }
            1 => out.push(vec![0, 0xFC, 1, 2, 3, if more { 8 } else { 2 }, 0, 0, 0]),
            _ => {
                let columns = rng.between(1, 3);
                out.push(vec![columns.to_le_bytes()[0]]);
                out.extend((0..columns).map(|_| b"\x03def".to_vec()));
                out.extend((!deprecate_eof).then(|| eof(false)));
                // A text row can start with the byte of an OK, and with that of a NULL.
                out.extend(
                    (0..rng.between(0, 3))
                        .map(|_| rng.pick(&[&b"\0"[..], b"\xfb", b"\x01a"]).to_vec()),
                );
                if rng.chance(10) {
                    out.push(error);
                    return out;
                }
                let status = if more { 8 } else { 2 };
                out.push(if deprecate_eof { vec![0xFE, 0, 0, status, 0, 0, 0] } else { eof(more) });
            }
        }
        if !more {
            return out;
        }
    }
}

fn mysql_reply_end(rng: &mut Rng) {
    let (prepare, deprecate_eof) = (rng.chance(30), rng.chance(50));
    let packets = mysql_reply(rng, prepare, deprecate_eof);
    let mut cut = ReplyCut::new(prepare, deprecate_eof);
    let ends: Vec<bool> = packets.iter().map(|packet| cut.feed(packet).unwrap()).collect();
    assert_eq!(ends.iter().position(|end| *end), Some(packets.len() - 1), "{packets:?}");
    let mut cut = ReplyCut::new(prepare, deprecate_eof);
    for packet in &packets {
        let changed = if rng.chance(30) { mutate(rng, packet) } else { packet.clone() };
        if cut.feed(&changed).is_err() {
            break;
        }
    }
    let wire = encode_packet(0, &packets[0]);
    assert_eq!(mysql_packet(&wire).unwrap().unwrap().0.payload, packets[0]);
}

pub fn mongo_doc(rng: &mut Rng) -> RawDocumentBuf {
    let id = ObjectId::from_bytes([7; 12]);
    let items: RawArrayBuf = (0..rng.between(0, 3)).map(|_| rawdoc! {"_id": id}).collect();
    rawdoc! {"find": "items", "filter": {"_id": id, "t": rng.text("ab", 3)}, "in": items, "$db": "shop"}
}

fn mongo(rng: &mut Rng) {
    let (mut body, documents) = (mongo_doc(rng), [mongo_doc(rng), mongo_doc(rng)]);
    let untagged = body.clone();
    let op = op_id(rng);
    let comment = rng.pick(&[format!("reproit:{op}"), format!("/*reproit:{op}*/ x")]).clone();
    assert_eq!(comment_tag(&comment).as_ref(), Some(&op));
    body.append(cstr!("comment"), comment.as_str());
    let sequences: Vec<_> = (0..rng.between(0, 2))
        .map(|i| (["documents", "updates"][i], documents.iter().map(|d| &**d).collect()))
        .collect();
    let head = Header { request_id: 1, response_to: 0, op_code: OP_MSG };
    let wire = encode_op_msg(head, 0, body.as_bytes(), &sequences);
    let parsed = parse_op_msg(&wire).unwrap();
    assert_eq!((parsed.body, &parsed.sequences), (&*body, &sequences));
    let command = read_command(None, parsed.body, &parsed.sequences).unwrap();
    assert_eq!((command.tag, command.stripped), (Some(op), Some(untagged)));
    // The length in the header says how many sections there are, so a cut between them is whole.
    let part = |count| encode_op_msg(head, 0, body.as_bytes(), &sequences[..count]).len();
    let ends: Vec<usize> = (0..sequences.len()).map(part).collect();
    prefixes_fail(rng, "OP_MSG", &wire, &ends, |msg| parse_op_msg(msg).is_ok());
    let changed = mutate(rng, &wire);
    if let Ok(msg) = parse_op_msg(&changed) {
        let _ = read_command(None, msg.body, &msg.sequences);
        let _ = (mask_object_ids(msg.body, 0), without(msg.body, &["find"]));
    }
    for op_code in [OP_MSG, OP_REPLY] {
        let reply = encode_reply(op_code, 1, 2, body.as_bytes());
        assert_eq!(reply_doc(&reply, op_code).unwrap(), &*body);
        prefixes_fail(rng, "reply", &reply, &[], |msg| reply_doc(msg, op_code).is_ok());
        let _ = reply_doc(&mutate(rng, &reply), op_code);
    }
    let _ = raw(&mutate(rng, body.as_bytes())).map(|doc| mask_object_ids(doc, 0));
}

fn mssql(rng: &mut Rng) {
    let mut payload = all_headers(0);
    payload.extend([4, 0, b'p', 0, b'r', 0, b'o', 0, b'c', 0, 0, 0]);
    let start = payload.len();
    let (mut ends, mut values) = (vec![start], Vec::new());
    for i in 0..rng.between(0, 4) {
        let text = rng.text("ab'*/", 5);
        let (info, bytes, value) = match rng.below(4) {
            0 => (&NVARCHAR_INFO[..], nvarchar(&text), Some(Body::Text(text))),
            1 => (&NVARCHAR_MAX_INFO[..], nvarchar_plp(&text), Some(Body::Text(text))),
            2 => (&NVARCHAR_MAX_INFO[..], vec![0xFF; 8], None),
            _ => (&[0x26, 4][..], int4(7), Some(Body::from_bytes(&7i32.to_le_bytes()))),
        };
        payload.extend(param(&format!("@p{i}"), 0, info, &bytes));
        ends.push(payload.len());
        values.push(value);
    }
    let parse = |payload: &[u8]| parse_request(RPC, payload);
    let Call::Mssql { kind: MssqlKind::Rpc, sql, params, .. } = parse(&payload).unwrap().call
    else {
        panic!("not an RPC");
    };
    assert_eq!((sql.as_str(), params.into_iter().map(|p| p.value).collect()), ("proc", values));
    prefixes_fail(rng, "RPC", &payload, &ends, |payload| parse(payload).is_ok());
    // The chunks of a value must hold as many bytes as the value says it has.
    let mut wrong = nvarchar_plp("abcd");
    wrong[0] = *rng.pick(&[0, 2, 6]);
    let wrong = [&payload[..start], &param("@p", 0, &NVARCHAR_MAX_INFO, &wrong)].concat();
    assert!(parse(&wrong).is_err(), "a PLP length that its chunks do not have");
    for kind in [1, 3, 14] {
        let _ = parse_request(kind, &mutate(rng, &payload));
    }
}

fn mssql_login(rng: &mut Rng) {
    let options = (0..rng.between(0, 5)).map(|_| (rng.bytes(1)[0] & 0x7F, blob(rng))).collect();
    let pre = Prelogin { options };
    assert_eq!(Prelogin::parse(&pre.encode()).unwrap(), pre);
    prefixes_fail(rng, "prelogin", &pre.encode(), &[], |payload| Prelogin::parse(payload).is_ok());
    let _ = Prelogin::parse(&mutate(rng, &pre.encode()));
    let login = login7("sa", "pw", "shop", |_| {});
    let parsed = Login7::parse(&login).unwrap();
    assert_eq!((parsed.database.as_str(), parsed.multi_round), ("shop", false));
    prefixes_fail(rng, "login7", &login, &[], |payload| Login7::parse(payload).is_ok());
    let _ = Login7::parse(&mutate(rng, &login));
    let reply = login_reply("shop", 8000, 0x7400_0004);
    assert_eq!(login_outcome(&reply), LoginOutcome::Accepted);
    assert_eq!(recorded_login(&reply).packet_size, Some(8000));
    let changed = mutate(rng, &[reply, done(0x20, 0, 0)].concat());
    let _ = (login_outcome(&changed), recorded_login(&changed), ends_with_attention(&changed));
}

fn varint(out: &mut Vec<u8>, value: usize) {
    out.put_uvarint(u32::try_from(value * 2).unwrap());
}

fn varint_bytes(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    // Zigzag for -1, which is null.
    match bytes {
        Some(bytes) => varint(out, bytes.len()),
        None => out.push(1),
    }
    out.extend(bytes.unwrap_or_default());
}

/// A magic 2 batch that says it has `count` records.
fn batch(rng: &mut Rng, records: &[KafkaRecord], count: usize) -> Vec<u8> {
    let bytes = |body: &Option<Body>| body.as_ref().map(|body| body.to_bytes().unwrap());
    let mut body = [&[0xFF; 4][..], &[2], &rng.bytes(4), &[0; 36], &be32(count)].concat();
    for record in records {
        let mut out = vec![0, 0, 0];
        varint_bytes(&mut out, bytes(&record.key).as_deref());
        varint_bytes(&mut out, bytes(&record.value).as_deref());
        varint(&mut out, record.headers.len());
        for (name, value) in &record.headers {
            varint_bytes(&mut out, Some(name.as_bytes()));
            varint_bytes(&mut out, Some(value.as_bytes()));
        }
        varint(&mut body, out.len());
        body.extend(out);
    }
    [&[0; 8][..], &be32(body.len()), &body].concat()
}

/// A Produce body for one topic. `miscount` is added to the record count of each batch.
fn produce(rng: &mut Rng, topic: &[u8], parts: &[Vec<KafkaRecord>], miscount: usize) -> Vec<u8> {
    let head = [&[0xFF, 0xFF, 0, 1, 0, 0, 3, 0xE8, 0, 0, 0, 1][..], &be16(topic.len())].concat();
    let mut out = [&head, topic, &be32(parts.len())].concat();
    for (index, records) in parts.iter().enumerate() {
        let blob = batch(rng, records, records.len() - miscount);
        out.extend([&be32(index)[..], &be32(blob.len()), &blob].concat());
    }
    out
}

fn kafka(rng: &mut Rng) {
    let (topic, op) = (rng.text("abc.", 9), op_id(rng));
    let parts: Vec<Vec<KafkaRecord>> = (0..if rng.chance(50) { 1 } else { 2 })
        .map(|partition| {
            let record = |rng: &mut Rng| KafkaRecord {
                topic: topic.clone(),
                partition,
                key: rng.chance(50).then(|| Body::from_bytes(&blob(rng))),
                value: rng.chance(80).then(|| Body::from_bytes(&blob(rng))),
                headers: vec![("reproit-op".into(), op.to_string())],
            };
            (0..rng.between(1, 3)).map(|_| record(rng)).collect()
        })
        .collect();
    let body = produce(rng, topic.as_bytes(), &parts, 0);
    let request = parse_produce(&body).unwrap();
    let layout = vec![(topic.clone(), (0..).take(parts.len()).collect::<Vec<i32>>())];
    let expected = ProduceRequest { acks: 1, topics: layout.clone(), records: parts.concat() };
    assert_eq!(request, expected);
    assert!(request.records.iter().all(|r| record_tag(r) == RecordTag::Op(op.clone())));
    prefixes_fail(rng, "produce", &body, &[], |body| parse_produce(body).is_ok());
    let short = produce(rng, topic.as_bytes(), &parts, 1);
    assert!(parse_produce(&short).is_err(), "records after the count of a batch");
    assert!(parse_produce(&[&body[..], b"x"].concat()).is_err(), "bytes after a Produce");
    let odd = odd_topic(rng);
    for body in [mutate(rng, &body), produce(rng, &odd, &parts, 0)] {
        if let Ok(request) = parse_produce(&body) {
            let _ = encode_produce_response(1, 8, &request.topics, &[], (0, 0));
        }
    }
    let version = i16::try_from(rng.between(3, 8)).unwrap();
    let results: Vec<(i16, i64)> = parts.iter().map(|_| (2, 77)).collect();
    let reply = encode_produce_response(1, version, &layout, &results, (0, 0));
    assert_eq!(parse_produce_response(&reply[4..], version).unwrap(), results);
    let _ = parse_produce_response(&mutate(rng, &reply[4..]), version);
}

/// A topic name that is not UTF-8. Its text form can be three times as long.
fn odd_topic(rng: &mut Rng) -> Vec<u8> {
    let len = *rng.pick(&[1, 40, 10_922, 10_923, 32_767]);
    vec![0xFF; len]
}

fn kafka_meta(rng: &mut Rng) {
    let version = i16::try_from(rng.between(0, 8)).unwrap();
    let names: Vec<Vec<u8>> = (0..rng.between(1, 3))
        .map(|_| if rng.chance(20) { odd_topic(rng) } else { rng.text("ab.", 4).into_bytes() })
        .collect();
    let mut body = be32(names.len()).to_vec();
    body.extend(names.iter().flat_map(|name| [&be16(name.len())[..], name].concat()));
    if body.len() < 200 {
        prefixes_fail(rng, "metadata", &body, &[], |body| {
            parse_metadata_topics(body, version).is_ok()
                || names.iter().any(|name| name[0] == 0xFF)
                    && body.len() == 4 + names.iter().map(|name| 2 + name.len()).sum::<usize>()
        });
    }
    let topics = parse_metadata_topics(&body, version).ok().flatten().unwrap_or_default();
    let reply = synth_metadata(1, version, &topics, ("127.0.0.1", 9092));
    let moved = rewrite_metadata(&reply[4..], version, "10.0.0.1", 1234).unwrap();
    assert_eq!(moved, synth_metadata(1, version, &topics, ("10.0.0.1", 1234)));
    let _ = rewrite_metadata(&mutate(rng, &reply[4..]), version, "h", 1);
    let mut versions = synth_api_versions(1, version.min(4))[4..].to_vec();
    let before = versions.clone();
    cap_api_versions(&mut versions, version.min(4)).unwrap();
    assert_eq!(versions, before, "replay offers no version over the cap");
    let _ = cap_api_versions(&mut mutate(rng, &versions), version);
    let _ = (
        RequestHeader::parse(&mutate(rng, &body)),
        parse_metadata_topics(&mutate(rng, &body), version),
    );
}

fn amqp(rng: &mut Rng) {
    let value = rng.text("ab/*", 9);
    let field = |v| amqp_codec::AmqpField::Str(v);
    let table = amqp_codec::encode_amqp_table(&[
        ("reproit-op", field(&value)),
        ("t", amqp_codec::AmqpField::Table(vec![("x", field("y"))])),
        ("b", amqp_codec::AmqpField::Bool(true)),
    ]);
    let expected = [("reproit-op", value.as_str()), ("t", "[table]"), ("b", "true")];
    let decoded = amqp_codec::decode_amqp_headers(&table[4..]).unwrap();
    assert_eq!(decoded, expected.map(|(name, value)| (name.to_owned(), value.to_owned())));
    let first = 1 + 10 + 1 + 4 + value.len();
    let ends = [0, first, table.len() - 4 - 4];
    prefixes_fail(rng, "table", &table[4..], &ends, |t| amqp_codec::decode_amqp_headers(t).is_ok());
    let _ = amqp_codec::decode_amqp_headers(&mutate(rng, &table[4..]));
}

fn nats(rng: &mut Rng) {
    let block = b"NATS/1.0\r\nreproit-op: a:b\r\nB:\r\n\r\n";
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    assert_eq!(parse_headers(block), [pair("reproit-op", "a:b"), pair("B", "")]);
    let headers = parse_headers(&mutate(rng, block));
    let _ = clean_headers(&headers);
    let subject = rng.text("ab.*>", 6);
    let _ = subject_matches(&rng.text("ab.*>", 6), &subject);
    assert!(subject_matches(&subject.replace('>', "a"), &subject.replace('>', "a")));
}
