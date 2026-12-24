//! Kafka framing, `RecordBatch` parsing, the version cap, the `Metadata` rewrite, record and
//! replay of Produce, and fail open on what the proxy does not record.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, scripted, start};
use reproit_proxy::kafka_codec::{Put, Reader, frame, parse_records, with_size};
use reproit_proxy::kafka_meta::{cap_api_versions, rewrite_metadata};
use reproit_proxy::kafka_produce::{encode_produce_response, parse_produce_response};
use reproit_proxy::{Attribution, KafkaProxy, MAX_FRAME_BYTES, Mode, Replayed, Stats};
use reproit_record::{Answer, Body, Call, KafkaRecord, Reply};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

fn varint(out: &mut Vec<u8>, value: i64) {
    let mut zig = ((value << 1) ^ (value >> 63)).cast_unsigned();
    while zig >= 0x80 {
        out.push(u8::try_from(zig & 0x7f).unwrap() | 0x80);
        zig >>= 7;
    }
    out.push(u8::try_from(zig).unwrap());
}

fn varint_bytes(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    varint(out, bytes.map_or(-1, |b| i64::try_from(b.len()).unwrap()));
    out.extend(bytes.unwrap_or_default());
}

/// One record: key, value, and headers.
fn record(key: Option<&str>, value: &str, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut body = vec![0u8, 0, 0]; // attributes, timestamp delta, offset delta
    varint_bytes(&mut body, key.map(str::as_bytes));
    varint_bytes(&mut body, Some(value.as_bytes()));
    varint(&mut body, i64::try_from(headers.len()).unwrap());
    for (name, val) in headers {
        varint_bytes(&mut body, Some(name.as_bytes()));
        varint_bytes(&mut body, Some(val.as_bytes()));
    }
    let mut out = Vec::new();
    varint(&mut out, i64::try_from(body.len()).unwrap());
    [out, body].concat()
}

/// A magic 2 batch with the compression bits `codec` and magic `magic`.
fn batch_with(records: &[Vec<u8>], codec: i16, magic: i8) -> Vec<u8> {
    let mut body = Vec::new();
    body.put_i32(-1); // partition leader epoch
    body.push(magic.cast_unsigned());
    body.put_i32(0); // crc: the proxy does not check it
    body.put_i16(codec);
    body.extend([0u8; 20]); // last offset delta, first and max timestamp
    body.put_i64(-1);
    body.put_i16(-1);
    body.put_i32(-1);
    body.put_i32(i32::try_from(records.len()).unwrap());
    body.extend(records.concat());
    let mut out = Vec::new();
    out.put_i64(0);
    out.put_i32(i32::try_from(body.len()).unwrap());
    [out, body].concat()
}

fn batch(records: &[Vec<u8>]) -> Vec<u8> {
    batch_with(records, 0, 2)
}

fn header(api: i16, version: i16, corr: i32) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_i16(api);
    out.put_i16(version);
    out.put_i32(corr);
    out.put_string("test");
    out
}

/// A Produce request frame for one topic and partition holding `blob`.
fn produce(
    version: i16,
    corr: i32,
    acks: i16,
    topic: &str,
    partition: i32,
    blob: &[u8],
) -> Vec<u8> {
    let mut out = header(0, version, corr);
    out.put_null_string();
    out.put_i16(acks);
    out.put_i32(1000);
    out.put_i32(1);
    out.put_string(topic);
    out.put_i32(1);
    out.put_i32(partition);
    out.put_i32(i32::try_from(blob.len()).unwrap());
    out.extend(blob);
    with_size(&out)
}

fn topics(topic: &str, partition: i32) -> Vec<(String, Vec<i32>)> {
    vec![(topic.to_owned(), vec![partition])]
}

fn hello() -> KafkaRecord {
    KafkaRecord {
        topic: "orders".into(),
        partition: 0,
        key: Some(Body::Text("k".into())),
        value: Some(Body::Text("hello".into())),
        headers: vec![("reproit-op".into(), "op1".into())],
    }
}

fn hello_blob() -> Vec<u8> {
    batch(&[record(Some("k"), "hello", &[("reproit-op", "op1")])])
}

async fn connect(mode: Mode, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(KafkaProxy { mode }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
}

#[test]
fn frames_and_varints() {
    assert!(frame(b"\0\0").unwrap().is_none());
    assert!(frame(b"\0\0\0\x05ab").unwrap().is_none());
    assert_eq!(frame(b"\0\0\0\x02abc").unwrap(), Some((&b"ab"[..], 6)));
    assert!(frame(&(-1i32).to_be_bytes()).is_err());
    let over = i32::try_from(MAX_FRAME_BYTES + 1).unwrap();
    assert!(frame(&over.to_be_bytes()).is_err());
    for value in [0i64, 1, -1, 63, -64, 300, -300, i64::from(i32::MAX), i64::from(i32::MIN)] {
        let mut bytes = Vec::new();
        varint(&mut bytes, value);
        assert_eq!(Reader::new(&bytes).varlong().unwrap(), value);
        assert_eq!(i64::from(Reader::new(&bytes).varint().unwrap()), value);
    }
    let mut unsigned = Vec::new();
    unsigned.put_uvarint(300);
    assert_eq!(
        (unsigned.as_slice(), Reader::new(&unsigned).uvarint().unwrap()),
        (&[0xac, 2][..], 300)
    );
    assert!(Reader::new(&[0x80; 11]).varlong().is_err());
    assert!(Reader::new(&[0x80]).uvarint().is_err());
}

#[test]
fn record_batches_hold_keys_values_headers_and_the_op() {
    let blob = [
        batch(&[
            record(Some("k"), "v", &[("a", "1"), ("reproit-op", "op1")]),
            record(None, "x", &[]),
        ]),
        batch(&[record(Some("k2"), "v2", &[])]),
    ]
    .concat();
    let mut out = Vec::new();
    parse_records(&blob, "t", 3, &mut out).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].key, Some(Body::Text("k".into())));
    assert_eq!(out[0].headers, [("a".into(), "1".into()), ("reproit-op".into(), "op1".into())]);
    assert_eq!((out[1].key.clone(), out[1].partition), (None, 3));
    assert_eq!(out[2].value, Some(Body::Text("v2".into())));
    let on = |records| reproit_record::Call::Kafka { records };
    let mut moved = out.clone();
    for r in &mut moved {
        r.partition = 9;
        r.headers.clear();
    }
    assert_eq!(on(out.clone()).key(), on(moved).key(), "partition and headers are not in the key");
    assert!(on(out.clone()).key().as_str().starts_with("kafka:produce:"));
    assert_ne!(on(out[..2].to_vec()).key(), on(out).key());

    let bad = [
        batch_with(&[record(None, "v", &[])], 1, 2),
        batch_with(&[record(None, "v", &[])], 0, 1),
        hello_blob()[..40].to_vec(),
        [hello_blob(), vec![0; 5]].concat(),
    ];
    for blob in bad {
        assert!(parse_records(&blob, "t", 0, &mut Vec::new()).is_err());
    }
}

fn api_versions_reply(version: i16, corr: i32, max_produce: i16, max_fetch: i16) -> Vec<u8> {
    let entries = [(0i16, 0, max_produce), (1, 0, max_fetch), (3, 0, 12), (22, 0, 4)];
    let mut out = Vec::new();
    out.put_i32(corr);
    out.put_i16(0);
    let compact = version >= 3;
    out.extend(if compact { vec![5] } else { 4i32.to_be_bytes().to_vec() });
    for (key, min, max) in entries {
        out.put_i16(key);
        out.put_i16(min);
        out.put_i16(max);
        if compact {
            out.put_uvarint(0);
        }
    }
    if version >= 1 {
        out.put_i32(0);
    }
    if compact {
        out.put_uvarint(0);
    }
    out
}

#[test]
fn api_versions_are_capped_in_place() {
    for version in [0, 1, 2, 3] {
        let mut body = api_versions_reply(version, 7, 9, 13);
        let size = body.len();
        cap_api_versions(&mut body, version).unwrap();
        // The reply has Metadata at 12 and InitProducerId at 4: the caps are 8 and 1.
        assert_eq!(body.len(), size);
        let max_of = |bytes: &[u8], key: i16| -> i16 {
            let step = if version >= 3 { 7 } else { 6 };
            let start = if version >= 3 { 7 } else { 10 };
            (0..4)
                .map(|n| &bytes[start + n * step..])
                .find(|e| i16::from_be_bytes([e[0], e[1]]) == key)
                .map(|e| i16::from_be_bytes([e[4], e[5]]))
                .unwrap()
        };
        assert_eq!([0, 1, 3, 22].map(|k| max_of(&body, k)), [8, 13, 8, 1]);
    }
    // An unsupported-version reply and a short body pass or fail without a change.
    let mut refused = api_versions_reply(0, 7, 9, 13);
    refused[4..6].copy_from_slice(&35i16.to_be_bytes());
    let before = refused.clone();
    cap_api_versions(&mut refused, 3).unwrap();
    assert_eq!(refused, before);
    assert!(cap_api_versions(&mut api_versions_reply(2, 7, 9, 13)[..20].to_vec(), 2).is_err());
}

fn metadata_reply(version: i16, host: &str, port: i32) -> (Vec<u8>, Vec<u8>) {
    let mut out = Vec::new();
    out.put_i32(2);
    if version >= 3 {
        out.put_i32(5);
    }
    out.put_i32(2);
    for node in [5, 6] {
        out.put_i32(node);
        out.put_string(host);
        out.put_i32(port);
        if version >= 1 {
            out.put_string("rack-a");
        }
    }
    let mut tail = Vec::new();
    if version >= 2 {
        tail.put_string("cluster");
    }
    tail.put_i32(5);
    tail.extend(b"\0\0\0\x01\0\0\0\x06orders\0".iter());
    (out, tail)
}

#[test]
fn metadata_brokers_point_at_the_proxy() {
    for version in [1, 6] {
        let (head, tail) = metadata_reply(version, "kafka-1.internal", 9092);
        let body = [head, tail.clone()].concat();
        let got = rewrite_metadata(&body, version, "127.0.0.1", 4242).unwrap();
        let (want_head, _) = metadata_reply(version, "127.0.0.1", 4242);
        assert_eq!(got, with_size(&[want_head, tail].concat()));
        let size = i32::from_be_bytes(got[..4].try_into().unwrap());
        assert_eq!(usize::try_from(size).unwrap(), got.len() - 4);
    }
    let (head, _) = metadata_reply(1, "h", 1);
    assert!(rewrite_metadata(&head[..12], 1, "h", 1).is_err());
}

#[tokio::test]
async fn record_produce_pairs_the_reply_and_rewrites_the_handshake() {
    let versions = [header(18, 2, 1), vec![0, 0]].concat();
    let meta_req = [header(3, 1, 2), vec![0, 0, 0, 0]].concat();
    let (head, tail) = metadata_reply(1, "kafka-1.internal", 9092);
    let meta_body = [head, tail.clone()].concat();
    let request = produce(7, 3, -1, "orders", 0, &hello_blob());
    let reply = encode_produce_response(3, 7, &topics("orders", 0), &[(0, 42)], (0, 0));
    let (upstream, server) = scripted(vec![
        (with_size(&versions), with_size(&api_versions_reply(2, 1, 9, 13)[..])),
        (with_size(&meta_req), with_size(&meta_body)),
        (request.clone(), reply.clone()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    let capped = with_size(&{
        let mut body = api_versions_reply(2, 1, 9, 13);
        cap_api_versions(&mut body, 2).unwrap();
        body
    });
    assert_eq!(exchange(&mut client, &with_size(&versions), &capped).await, capped);
    let port = i32::from(client.peer_addr().unwrap().port());
    let (head, _) = metadata_reply(1, "127.0.0.1", port);
    let want = with_size(&[head, tail].concat());
    assert_eq!(exchange(&mut client, &with_size(&meta_req), &want).await, want);
    assert_eq!(exchange(&mut client, &request, &reply).await, reply);
    drop(client);
    server.await.unwrap();
    let effects = hub.effects();
    assert_eq!(effects.len(), 1);
    let (attribution, effect, support) = &effects[0];
    assert_eq!(
        (attribution.clone(), *support),
        (Attribution::Op("op1".to_owned().try_into().unwrap()), false)
    );
    assert_eq!(effect.call, Call::Kafka { records: vec![hello()] });
    assert_eq!(effect.reply, Reply::Kafka { version: 7, wire: Body::from_bytes(&reply) });
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.fail_open), (1, 1, 0));
    assert_eq!(hub.settled_open_calls().await, 0);

    let replay_hub = FakeHub::replaying(&hub);
    let (mut client, stats) = connect(Mode::Replay, &replay_hub).await;
    // The reply for v3 has the recorded offset, and the layout of v3.
    let v3 = produce(3, 11, 1, "orders", 0, &hello_blob());
    let want = encode_produce_response(11, 3, &topics("orders", 0), &[(0, 42)], (0, 0));
    assert_eq!(exchange(&mut client, &v3, &want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 0, 1));
    assert_eq!(parse_produce_response(&reply[4..], 7).unwrap(), [(0, 42)]);
}

#[tokio::test]
async fn acks_zero_is_recorded_at_once_and_has_no_reply() {
    let request = produce(5, 1, 0, "orders", 0, &hello_blob());
    let ping = [header(18, 0, 2)].concat();
    let (upstream, server) = scripted(vec![
        (request.clone(), Vec::new()),
        (with_size(&ping), with_size(&api_versions_reply(0, 2, 8, 1)[..])),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    let want = with_size(&{
        let mut body = api_versions_reply(0, 2, 8, 1);
        cap_api_versions(&mut body, 0).unwrap();
        body
    });
    let all = [request.clone(), with_size(&ping)].concat();
    assert_eq!(exchange(&mut client, &all, &want).await, want, "the next reply is not shifted");
    drop(client);
    server.await.unwrap();
    let effects = hub.effects();
    assert_eq!(effects[0].1.reply, Reply::Kafka { version: 5, wire: Body::default() });
    assert_eq!(stats.snapshot().calls, 1);

    // Replay: acks=0 gets no reply but still uses the recording (a ping shows the order).
    let replay_hub = FakeHub::replaying(&hub);
    let (mut client, stats) = connect(Mode::Replay, &replay_hub).await;
    let init = with_size(&header(22, 1, 8));
    let want = init_producer_reply(8);
    let got = exchange(&mut client, &[request, init].concat(), &want).await;
    assert_eq!(got, want);
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.divergent_replies), (1, 0));
}

#[tokio::test]
async fn record_fails_open_and_relays_every_byte() {
    let compressed = batch_with(&[record(None, "v", &[])], 1, 2);
    let mut oversized = i32::MAX.to_be_bytes().to_vec();
    oversized.extend(b"abc");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("fetch", with_size(&header(1, 4, 1))),
        ("join group", with_size(&header(11, 2, 1))),
        ("sync group", with_size(&header(14, 1, 1))),
        ("sasl handshake", with_size(&header(17, 1, 1))),
        ("compressed", produce(7, 1, 1, "t", 0, &compressed)),
        ("produce v9", produce(9, 1, 1, "t", 0, &hello_blob())),
        ("oversized", oversized),
        ("malformed", with_size(b"\x00\x00\x00")),
    ];
    for (name, send) in cases {
        let reply = b"anything the server says".to_vec();
        let (upstream, server) = scripted(vec![(send.clone(), reply.clone())]).await;
        let hub = Arc::new(FakeHub::default());
        let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
        assert_eq!(exchange(&mut client, &send, &reply).await, reply, "{name}");
        drop(client);
        assert_eq!(server.await.unwrap()[0], send, "{name}");
        assert_eq!((stats.snapshot().fail_open, hub.effects().len()), (1, 0), "{name}");
        assert_eq!(hub.settled_open_calls().await, 0, "{name}");
    }
}

fn init_producer_reply(corr: i32) -> Vec<u8> {
    // Correlation ID, throttle time, error, producer ID 1000, epoch.
    let parts = [&corr.to_be_bytes()[..], &[0; 6], &1000i64.to_be_bytes(), &[0, 0]];
    with_size(&parts.concat())
}

fn synth_expect_v0() -> Vec<u8> {
    let mut body = vec![0, 0, 0, 4, 0, 0, 0, 0, 0, 4];
    for (key, min, max) in [(0i16, 3i16, 8i16), (3, 0, 8), (18, 0, 4), (22, 0, 1)] {
        body.extend([key, min, max].map(i16::to_be_bytes).concat());
    }
    with_size(&body)
}

#[tokio::test]
async fn replay_synthesizes_the_handshake() {
    let hub = Arc::new(FakeHub::default());
    let (mut client, _) = connect(Mode::Replay, &hub).await;
    let want = synth_expect_v0();
    assert_eq!(exchange(&mut client, &with_size(&header(18, 0, 4)), &want).await, want);
    for version in [1, 2, 3] {
        let send =
            with_size(&[header(18, version, 4), vec![0; usize::from(version >= 3) * 2]].concat());
        let mut got = vec![0; 4];
        let reply = exchange(&mut client, &send, &got).await;
        let size = usize::try_from(i32::from_be_bytes(reply[..4].try_into().unwrap())).unwrap();
        got = vec![0; size];
        client.read_exact(&mut got).await.unwrap();
        // Capping the synthesized reply changes nothing: it is within the caps already.
        let mut capped = got.clone();
        cap_api_versions(&mut capped, version).unwrap();
        assert_eq!(capped, got);
        assert_eq!(&got[..6], &[0, 0, 0, 4, 0, 0]);
    }
    // InitProducerId, and Metadata for one topic and for all.
    let want = init_producer_reply(5);
    assert_eq!(exchange(&mut client, &with_size(&header(22, 0, 5)), &want).await, want);

    let addr = client.peer_addr().unwrap();
    let mut req = header(3, 1, 6);
    req.put_i32(1);
    req.put_string("orders");
    let mut meta = Vec::new();
    meta.put_i32(6);
    meta.put_i32(1);
    meta.put_i32(1);
    meta.put_string(&addr.ip().to_string());
    meta.put_i32(i32::from(addr.port()));
    meta.put_null_string();
    meta.put_i32(1);
    meta.put_i32(1);
    meta.put_i16(0);
    meta.put_string("orders");
    meta.push(0);
    meta.put_i32(1);
    meta.put_i16(0);
    meta.put_i32(0);
    meta.put_i32(1);
    meta.put_i32(1);
    meta.put_i32(1);
    meta.put_i32(1);
    meta.put_i32(1);
    let want = with_size(&meta);
    assert_eq!(exchange(&mut client, &with_size(&req), &want).await, want);
    let mut all = header(3, 1, 7);
    all.put_i32(-1);
    let got = exchange(&mut client, &with_size(&all), &[0; 4]).await;
    let size = usize::try_from(i32::from_be_bytes(got[..4].try_into().unwrap())).unwrap();
    let mut rest = vec![0; size];
    client.read_exact(&mut rest).await.unwrap();
    assert_eq!(&rest[rest.len() - 4..], &0i32.to_be_bytes(), "no topics");
}

#[tokio::test]
async fn replay_answers_faults_divergence_and_unknown_requests() {
    let hub = Arc::new(FakeHub::default());
    let blob = hello_blob();
    let call = Call::Kafka { records: vec![hello()] };
    let two = batch(&[record(Some("k"), "other", &[])]);
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    // No recording: error 2 (CORRUPT_MESSAGE) for the partition, and a divergence.
    let send = produce(8, 1, 1, "orders", 0, &blob);
    let want = encode_produce_response(1, 8, &topics("orders", 0), &[], (2, 0));
    assert_eq!(exchange(&mut client, &send, &want).await, want);
    assert_eq!(stats.snapshot().divergent_replies, 1);
    for (ack, code) in [(true, 0), (false, 2)] {
        hub.answer(&call, Replayed::Answer(Answer::Publish { ack }));
        let want = encode_produce_response(2, 6, &topics("orders", 0), &[], (code, 0));
        assert_eq!(exchange(&mut client, &produce(6, 2, 1, "orders", 0, &blob), &want).await, want);
    }
    let other = produce(3, 3, 1, "orders", 5, &two);
    let want = encode_produce_response(3, 3, &topics("orders", 5), &[], (2, 0));
    assert_eq!(exchange(&mut client, &other, &want).await, want);
    assert_eq!(stats.snapshot().divergent_replies, 2);
    // A fault hangs up with no reply, and so does a request that replay cannot serve.
    let fault = Replayed::Answer(Answer::Fault {
        protocol: reproit_record::Protocol::Kafka,
        fault: reproit_record::Fault::ConnectionRefused,
    });
    hub.answer(&call, fault);
    for send in [produce(6, 4, 1, "orders", 0, &blob), with_size(&header(1, 4, 5))] {
        let (mut client, _) = connect(Mode::Replay, &hub).await;
        tokio::io::AsyncWriteExt::write_all(&mut client, &send).await.unwrap();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap_or_default();
        assert_eq!(rest.len(), 0);
    }
}
