//! MongoDB framing and command rules: headers and partial input, `OP_MSG` sections and the
//! checksum flag, BSON field removal and `ObjectId` masking, tags, and call key normalization.

mod common;

use mongodb::bson::oid::ObjectId;
use mongodb::bson::raw::CStr;
use mongodb::bson::{RawDocument, RawDocumentBuf, Timestamp, doc, rawdoc};
use reproit_proxy::mongo_bson::{MAX_BSON_DEPTH, mask_object_ids, raw, without};
use reproit_proxy::mongo_wire::CommandKind::{App, Auth, Hello, Support};
use reproit_proxy::mongo_wire::{
    Header, OP_MSG, OP_QUERY, OP_REPLY, TOPOLOGY, comment_tag, encode_op_msg, encode_reply,
    mongo_message, parse_op_msg, read_command, reply_doc,
};
use reproit_proxy::{MAX_FRAME_BYTES, Mode, MongoProxy, ProxyError, Replayed};
use reproit_record::{Body, Call, Reply};

type Want = Result<Option<usize>, ()>;

fn msg(flags: u32, body: &RawDocument, seqs: &[(&str, Vec<&RawDocument>)]) -> Vec<u8> {
    let head = Header { request_id: 7, response_to: 0, op_code: OP_MSG };
    let mut out = encode_op_msg(head, 0, body.as_bytes(), seqs);
    out[16..20].copy_from_slice(&flags.to_le_bytes());
    out
}

fn key(body: &RawDocumentBuf, seqs: &[(&str, Vec<&RawDocument>)]) -> String {
    read_command(None, body, seqs).unwrap().call.key().as_str().to_owned()
}

#[test]
fn message_headers_and_partial_input() {
    let full = msg(0, &rawdoc! {"ping": 1}, &[]);
    let len = full.len();
    let big = u32::try_from(MAX_FRAME_BYTES + 1).unwrap().to_le_bytes();
    let cases: Vec<(Vec<u8>, Want)> = vec![
        (full.clone(), Ok(Some(len))),
        ([&full[..], b"next"].concat(), Ok(Some(len))),
        (full[..3].to_vec(), Ok(None)),
        (full[..len - 1].to_vec(), Ok(None)),
        (vec![15, 0, 0, 0], Err(())),
        (vec![255, 255, 255, 255], Err(())),
        (big.to_vec(), Err(())),
    ];
    for (bytes, want) in cases {
        let got = mongo_message(&bytes).map(|m| m.map(|(_, used)| used)).map_err(drop);
        assert_eq!(got, want, "{bytes:?}");
    }
}

#[test]
fn op_msg_sections_and_flags() {
    let body = rawdoc! {"insert": "items", "$db": "shop"};
    let (one, two) = (rawdoc! {"n": 1}, rawdoc! {"n": 2});
    let seq = vec![("documents", vec![&*one, &*two])];
    let wire = msg(0, &body, &seq);
    let parsed = parse_op_msg(&wire).unwrap();
    assert_eq!((parsed.body, parsed.sequences), (&*body, seq));
    // A checksum is not verified when read and is dropped when written.
    let mut with_sum = [msg(1, &body, &[]), vec![1, 2, 3, 4]].concat();
    let len = u32::try_from(with_sum.len()).unwrap();
    with_sum[..4].copy_from_slice(&len.to_le_bytes());
    let read = parse_op_msg(&with_sum).unwrap();
    assert_eq!((read.flags, read.body), (1, &*body));
    let head = Header { request_id: 7, response_to: 0, op_code: OP_MSG };
    let plain = msg(0, &body, &[]);
    assert_eq!(encode_op_msg(head, read.flags, read.body.as_bytes(), &[]), plain);
    let bad: Vec<Vec<u8>> = vec![
        msg(1 << 2, &body, &[]),
        [&plain[..], &[0], body.as_bytes()].concat(),
        plain[..20].to_vec(),
        [&plain[..], &[1, 9, 0, 0, 0]].concat(),
        [&plain[..], &[2, 5, 0, 0, 0, 0]].concat(),
    ];
    for bytes in bad {
        assert!(parse_op_msg(&bytes).is_err(), "{bytes:?}");
    }
}

#[test]
fn bson_remove_mask_and_bounds() {
    let id = ObjectId::new();
    let full = rawdoc! {"a": "x", "sub": {"_id": id, "list": [id, 2]}, "b": true};
    assert_eq!(without(&full, &["sub", "b"]).unwrap(), rawdoc! {"a": "x"});
    let zero = ObjectId::from_bytes([0; 12]);
    let masked = rawdoc! {"a": "x", "sub": {"_id": zero, "list": [zero, 2]}, "b": true};
    assert_eq!(mask_object_ids(&full, 0).unwrap(), masked);
    let mut deep = rawdoc! {};
    for _ in 0..=MAX_BSON_DEPTH {
        deep = rawdoc! {"d": deep};
    }
    assert!(matches!(mask_object_ids(&deep, 0), Err(ProxyError::Unsupported(_))));
    let mut long_string = rawdoc! {"find": "x", "$db": "s"}.into_bytes();
    long_string[10] = 200; // the length of the string "x" runs past the document
    assert!(read_command(None, raw(&long_string).unwrap(), &[]).is_err());
    assert!(raw(&full.as_bytes()[1..]).is_err());
    assert!(read_command(None, &rawdoc! {"find": "x"}, &[]).is_err(), "no $db");
}

#[test]
fn tags_and_call_keys() {
    let tags = [
        ("reproit:op-1", Some("op-1")),
        ("/*reproit:op_2*/ ", Some("op_2")),
        ("/*reproit:op3*/ note", Some("op3")),
        ("reproit:bad op", None),
        ("/*reproit:open", None),
        ("hello", None),
    ];
    for (comment, want) in tags {
        assert_eq!(comment_tag(comment).as_ref().map(reproit_record::OpId::as_str), want);
    }
    let (time, filter) = (Timestamp { time: 1, increment: 2 }, rawdoc! {"_id": ObjectId::new()});
    let plain = rawdoc! {"find": "items", "filter": filter.clone(), "$db": "shop"};
    let noisy = rawdoc! {
        "find": "items", "filter": {"_id": ObjectId::new()}, "lsid": {"id": 4}, "txnNumber": 2_i64,
        "$clusterTime": {"clusterTime": time}, "comment": "/*reproit:op9*/ ",
        "readConcern": {"afterClusterTime": time}, "$readPreference": {"mode": "primary"},
        "$db": "shop",
    };
    let tagged = read_command(None, &noisy, &[]).unwrap();
    assert_eq!(tagged.tag.as_ref().map(reproit_record::OpId::as_str), Some("op9"));
    assert_eq!(tagged.stripped.unwrap().get("comment").unwrap(), None);
    assert_eq!(key(&plain, &[]), key(&noisy, &[]));
    let level = rawdoc! {"find": "items", "filter": filter, "readConcern": {"level": "local"}, "$db": "shop"};
    assert_ne!(key(&plain, &[]), key(&level, &[]));
    let plain = read_command(None, &plain, &[]).unwrap();
    assert_eq!((plain.kind, plain.tag, plain.stripped), (App, None, None));
    // A document sequence keys like the same array in the body.
    let item = rawdoc! {"_id": ObjectId::new()};
    let in_body = rawdoc! {"insert": "i", "documents": [{"_id": ObjectId::new()}], "$db": "s"};
    let seq = [("documents", vec![&*item])];
    assert_eq!(key(&in_body, &[]), key(&rawdoc! {"insert": "i", "$db": "s"}, &seq));
    // Setup keys hold only the database and the command, not session or driver data.
    for (name, kind) in [("isMaster", Hello), ("saslStart", Auth), ("ping", Support)] {
        let name = <&CStr>::try_from(name).unwrap();
        let [a, b] =
            [1, 2].map(|n| read_command(None, &rawdoc! {(name): 1, "lsid": n, "$db": "a"}, &[]));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!((a.kind, a.call.key()), (kind, b.call.key()), "{name}");
    }
}

#[test]
fn hello_replies_and_reply_encoding() {
    let hello = rawdoc! {
        "isWritablePrimary": true, "setName": "rs0", "me": "a:1", "primary": "a:1",
        "hosts": ["a:1"], "topologyVersion": {"counter": 1_i64}, "compression": ["zstd"], "ok": 1.0,
    };
    let want = rawdoc! {"isWritablePrimary": true, "setName": "rs0", "ok": 1.0};
    assert_eq!(without(&hello, TOPOLOGY).unwrap(), want);
    for op_code in [OP_MSG, OP_REPLY] {
        let wire = encode_reply(op_code, 3, 9, want.as_bytes());
        let (head, len) = mongo_message(&wire).unwrap().unwrap();
        assert_eq!((head.request_id, head.response_to, head.op_code), (3, 9, op_code));
        assert_eq!((len, reply_doc(&wire, op_code).unwrap()), (wire.len(), &*want));
    }
    assert!(reply_doc(&msg(2, &want, &[]), OP_MSG).is_err(), "a streamed reply");
    assert!(reply_doc(&encode_reply(OP_REPLY, 1, 1, want.as_bytes()), OP_QUERY).is_err());
}

/// Nightscout reads its roles from `connectionStatus` when it starts. A bare `ok` broke the app.
#[tokio::test(flavor = "multi_thread")]
async fn replay_gives_the_recorded_reply_to_connection_status() {
    let hub = std::sync::Arc::new(common::FakeHub::default());
    let roles = doc! {"authInfo": {"authenticatedUserRoles": [{"role": "readWrite"}]}, "ok": 1.0};
    let call = Call::Mongo {
        db: "admin".to_owned(),
        command: "connectionStatus".to_owned(),
        doc: Body::from_bytes(rawdoc! {}.as_bytes()),
    };
    let wire = Body::from_bytes(&roles.to_vec().unwrap());
    hub.answer(&call, Replayed::Recorded(Reply::Mongo { wire }));
    let (addr, stats) = common::start(MongoProxy { mode: Mode::Replay }, &hub).await;
    let url = format!("mongodb://{addr}/?directConnection=true&serverSelectionTimeoutMS=5000");
    let admin = mongodb::Client::with_uri_str(url).await.unwrap().database("admin");
    assert_eq!(admin.run_command(doc! {"connectionStatus": 1}).await.unwrap(), roles);
    // Without a recorded reply, as in an authored capture, it is still a plain `ok`.
    assert_eq!(admin.run_command(doc! {"ping": 1}).await.unwrap(), doc! {"ok": 1.0});
    assert_eq!(stats.snapshot().divergent_replies, 0);
}
