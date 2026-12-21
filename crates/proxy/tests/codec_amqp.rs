//! AMQP 0-9-1 framing, field tables, publish assembly, confirms, fail open, and replay, over real
//! sockets with a scripted upstream.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, exchange, scripted, start};
use reproit_proxy::amqp_codec::{
    AMQP_HEADER, AmqpField, AmqpFrame, amqp_frame, amqp_method, confirm_frame, decode_amqp_headers,
    encode_amqp_frame, encode_amqp_table,
};
use reproit_proxy::{AmqpProxy, Attribution, MAX_FRAME_BYTES, Mode, Replayed, Stats};
use reproit_record::{Answer, Body, Call, Fault, Protocol, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const METHOD: u8 = 1;
const HEADER: u8 = 2;
const BODY: u8 = 3;

fn shortstr(text: &str) -> Vec<u8> {
    [&[u8::try_from(text.len()).unwrap()][..], text.as_bytes()].concat()
}

fn publish_method(channel: u16, exchange: &str, key: &str) -> Vec<u8> {
    let args = [&[0u8, 0][..], &shortstr(exchange), &shortstr(key), &[0]].concat();
    amqp_method(channel, 60, 40, &args)
}

fn content_header(channel: u16, size: u64, headers: &[(&str, AmqpField<'_>)]) -> Vec<u8> {
    let mut payload = [&60u16.to_be_bytes()[..], &[0, 0], &size.to_be_bytes()].concat();
    if headers.is_empty() {
        payload.extend([0, 0]);
    } else {
        payload.extend(0x2000u16.to_be_bytes());
        payload.extend(encode_amqp_table(headers));
    }
    encode_amqp_frame(HEADER, channel, &payload)
}

/// One publish: method, content header, and the body split into `chunk` byte frames.
fn publish(channel: u16, key: &str, op: Option<&str>, body: &[u8], chunk: usize) -> Vec<u8> {
    let headers: Vec<(&str, AmqpField)> =
        op.map(|op| ("reproit-op", AmqpField::Str(op))).into_iter().collect();
    let mut out = publish_method(channel, "ex", key);
    out.extend(content_header(channel, body.len() as u64, &headers));
    for part in body.chunks(chunk.max(1)) {
        out.extend(encode_amqp_frame(BODY, channel, part));
    }
    out
}

fn confirm_select(channel: u16) -> Vec<u8> {
    amqp_method(channel, 85, 10, &[0])
}

fn start_ok(user: &str, pass: &str) -> Vec<u8> {
    let response = [&[0u8][..], user.as_bytes(), &[0], pass.as_bytes()].concat();
    let args = [
        encode_amqp_table(&[("product", AmqpField::Str("test"))]),
        shortstr("PLAIN"),
        u32::try_from(response.len()).unwrap().to_be_bytes().to_vec(),
        response,
        [&2u32.to_be_bytes()[..], b"en"].concat(),
    ]
    .concat();
    amqp_method(0, 10, 11, &args)
}

fn ack_frame(channel: u16, tag: u64, multiple: bool, nack: bool) -> Vec<u8> {
    let method = if nack { 120 } else { 80 };
    amqp_method(channel, 60, method, &[&tag.to_be_bytes()[..], &[u8::from(multiple)]].concat())
}

fn heartbeat() -> Vec<u8> {
    encode_amqp_frame(8, 0, &[])
}

async fn connect(mode: Mode, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(AmqpProxy { mode }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
}

/// Reads one frame from the stream: kind, channel, payload.
async fn read_frame(stream: &mut TcpStream) -> (u8, u16, Vec<u8>) {
    let mut head = [0u8; 7];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut head))
        .await
        .expect("a frame arrives")
        .unwrap();
    let size = u32::from_be_bytes(head[3..7].try_into().unwrap()) as usize;
    let mut rest = vec![0; size + 1];
    stream.read_exact(&mut rest).await.unwrap();
    assert_eq!(rest.pop(), Some(0xCE));
    (head[0], u16::from_be_bytes([head[1], head[2]]), rest)
}

/// Reads one method frame and returns its channel, class, method, and arguments.
async fn read_method(stream: &mut TcpStream) -> (u16, u16, u16, Vec<u8>) {
    let (kind, channel, payload) = read_frame(stream).await;
    assert_eq!(kind, METHOD);
    let class = u16::from_be_bytes([payload[0], payload[1]]);
    let method = u16::from_be_bytes([payload[2], payload[3]]);
    (channel, class, method, payload[4..].to_vec())
}

async fn closed(stream: &mut TcpStream) -> bool {
    let mut rest = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest));
    end.await.expect("the connection ends").is_ok()
}

fn amqp_effects(hub: &FakeHub) -> Vec<(Attribution, Call, Reply)> {
    hub.effects().into_iter().map(|(a, e, _)| (a, e.call, e.reply)).collect()
}

fn op(id: &str) -> Attribution {
    Attribution::Op(id.to_owned().try_into().unwrap())
}

#[test]
fn framing_partial_and_invalid_frames() {
    let frame = encode_amqp_frame(METHOD, 3, b"abcd");
    for cut in 0..frame.len() {
        assert_eq!(amqp_frame(&frame[..cut]).unwrap(), None, "cut at {cut}");
    }
    let two = [frame.clone(), heartbeat()].concat();
    let (first, used) = amqp_frame(&two).unwrap().unwrap();
    assert_eq!((first, used), (AmqpFrame { kind: METHOD, channel: 3, payload: b"abcd" }, 12));
    let mut bad_end = frame.clone();
    *bad_end.last_mut().unwrap() = 0;
    assert!(amqp_frame(&bad_end).is_err());
    assert!(amqp_frame(&[9, 0, 0, 0, 0, 0, 0, 0xCE]).is_err(), "unknown type");
    let size = u32::try_from(MAX_FRAME_BYTES + 1).unwrap();
    assert!(amqp_frame(&[&[METHOD, 0, 0][..], &size.to_be_bytes()].concat()).is_err());
}

#[test]
fn field_tables_become_text_pairs() {
    let table = encode_amqp_table(&[
        ("s", AmqpField::Str("x")),
        ("t", AmqpField::Bool(true)),
        ("n", AmqpField::Table(vec![("k", AmqpField::Bool(false))])),
    ]);
    let headers = decode_amqp_headers(&table[4..]).unwrap();
    let want = [("s", "x"), ("t", "true"), ("n", "[table]")];
    assert_eq!(headers, want.map(|(a, b)| (a.to_owned(), b.to_owned())));

    let mut raw = Vec::new();
    for (name, kind, value) in [
        ("b", b'b', vec![0xFF]),
        ("B", b'B', vec![200]),
        ("s", b's', vec![0xFF, 0xFE]),
        ("u", b'u', vec![1, 0]),
        ("I", b'I', vec![0xFF, 0xFF, 0xFF, 0xFF]),
        ("i", b'i', vec![0, 0, 1, 0]),
        ("l", b'l', (-5i64).to_be_bytes().to_vec()),
        ("f", b'f', 1.5f32.to_be_bytes().to_vec()),
        ("d", b'd', 2.5f64.to_be_bytes().to_vec()),
        ("D", b'D', [&[2u8][..], &314u32.to_be_bytes()].concat()),
        ("x", b'x', [&2u32.to_be_bytes()[..], &[0xC3, 0x28]].concat()),
        ("A", b'A', [&2u32.to_be_bytes()[..], &[b't', 1]].concat()),
        ("T", b'T', 7u64.to_be_bytes().to_vec()),
        ("V", b'V', vec![]),
    ] {
        raw.extend(shortstr(name));
        raw.push(kind);
        raw.extend(value);
    }
    let got: Vec<String> = decode_amqp_headers(&raw).unwrap().into_iter().map(|h| h.1).collect();
    let want = ["-1", "200", "-2", "256", "-1", "256", "-5", "1.5", "2.5", "314e-2"];
    assert_eq!(got[..10], want);
    assert_eq!(got[10], "\u{c3}(".replace('\u{c3}', "\u{fffd}"));
    assert_eq!(got[11..], ["[array]", "7", ""]);
    assert!(decode_amqp_headers(&[1, b'a', b'?']).is_err());
    assert!(decode_amqp_headers(&[1, b'a', b'S', 0, 0, 0, 9]).is_err());
}

/// The handshake bytes and the reply that the scripted upstream gives, so a test can start.
fn handshake() -> (Vec<u8>, Vec<u8>) {
    let send = [AMQP_HEADER.to_vec(), start_ok("alice", "hunter2-secret")].concat();
    (send, amqp_method(0, 10, 30, &[0; 8]))
}

#[tokio::test]
async fn record_assembles_publishes_and_never_keeps_the_login() {
    let (hello, tune) = handshake();
    let big = vec![7u8; 300];
    let sends = [
        publish(1, "rk", Some("op1"), b"hello world", 4),
        publish(1, "empty", None, b"", 1),
        [publish(1, "big", Some("op2"), &big, 128), heartbeat()].concat(),
    ];
    let mut steps = vec![(hello.clone(), tune.clone())];
    steps.extend(sends.iter().map(|send| (send.clone(), heartbeat())));
    let (upstream, server) = scripted(steps).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    assert_eq!(exchange(&mut client, &hello, &tune).await, tune);
    for send in &sends {
        assert_eq!(exchange(&mut client, send, &heartbeat()).await, heartbeat());
    }
    drop(client);
    server.await.unwrap();

    let got = amqp_effects(&hub);
    assert_eq!(got.len(), 3);
    let empty = Reply::Amqp { wire: Body::default() };
    let tagged = vec![("reproit-op".to_owned(), "op1".to_owned())];
    let want = Call::Amqp {
        exchange: "ex".into(),
        routing_key: "rk".into(),
        headers: tagged,
        body: Body::from_bytes(b"hello world"),
    };
    assert_eq!((&got[0].0, &got[0].1, &got[0].2), (&op("op1"), &want, &empty));
    let Call::Amqp { routing_key, body, headers, .. } = &got[1].1 else { panic!("not amqp") };
    assert_eq!((routing_key.as_str(), body, headers.len()), ("empty", &Body::default(), 0));
    assert_eq!(got[1].0, Attribution::Boot);
    let Call::Amqp { body, .. } = &got[2].1 else { panic!("not amqp") };
    assert_eq!(body.to_bytes().unwrap(), big);
    assert_eq!(got[2].0, op("op2"));
    for (_, call, _) in &got {
        assert!(call.key().to_string().starts_with("amqp:publish:"), "{}", call.key());
        assert_eq!(call.key().protocol(), Protocol::Amqp);
    }
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.fail_open, snap.upstream_connects), (3, 0, 1));
    assert_eq!(hub.settled_open_calls().await, 0);
    let dump = format!("{:?}", hub.effects());
    for secret in ["hunter2", "alice", "PLAIN"] {
        assert!(!dump.contains(secret), "{secret} was recorded");
    }
}

#[tokio::test]
async fn confirm_mode_pairs_multiple_acks_and_nacks_with_each_tag() {
    let (hello, tune) = handshake();
    let mut all = confirm_select(2);
    all.extend((1..=4).flat_map(|n| publish(2, &format!("k{n}"), Some("op1"), b"x", 8)));
    let replies = [
        ack_frame(2, 2, true, false),
        ack_frame(2, 3, false, true),
        // A tag that no publish has: nothing to finish, and no failure.
        ack_frame(2, 99, false, false),
        // On a channel without confirms, which a broker never does: still no failure.
        ack_frame(5, 1, true, false),
        ack_frame(2, 4, true, true),
    ]
    .concat();
    let (upstream, server) =
        scripted(vec![(hello.clone(), tune.clone()), (all.clone(), replies.clone())]).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    assert_eq!(exchange(&mut client, &hello, &tune).await, tune);
    assert_eq!(exchange(&mut client, &all, &replies).await, replies);
    drop(client);
    server.await.unwrap();

    let got = amqp_effects(&hub);
    let wires: Vec<(String, Vec<u8>)> = got
        .iter()
        .map(|(_, call, reply)| {
            let Call::Amqp { routing_key, .. } = call else { panic!("not amqp") };
            let Reply::Amqp { wire } = reply else { panic!("not amqp") };
            (routing_key.clone(), wire.to_bytes().unwrap())
        })
        .collect();
    let want = vec![
        ("k1".to_owned(), confirm_frame(2, 1, true)),
        ("k2".to_owned(), confirm_frame(2, 2, true)),
        ("k3".to_owned(), confirm_frame(2, 3, false)),
        ("k4".to_owned(), confirm_frame(2, 4, false)),
    ];
    assert_eq!(wires, want);
    assert_eq!((stats.snapshot().calls, stats.snapshot().fail_open), (4, 0));
    assert_eq!(hub.settled_open_calls().await, 0);
}

#[tokio::test]
async fn an_unconfirmed_publish_is_released_when_the_connection_ends() {
    let (hello, tune) = handshake();
    let send = [confirm_select(1), publish(1, "k", Some("op1"), b"x", 8)].concat();
    let (upstream, server) =
        scripted(vec![(hello.clone(), tune.clone()), (send.clone(), heartbeat())]).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, _) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    assert_eq!(exchange(&mut client, &hello, &tune).await, tune);
    assert_eq!(exchange(&mut client, &send, &heartbeat()).await, heartbeat());
    drop(client);
    server.await.unwrap();
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(amqp_effects(&hub), []);
}

/// Fails open on `send` after an unconfirmed tagged publish, from the client or the server.
async fn fails_open(send: Vec<u8>, from_server: bool) {
    let (hello, tune) = handshake();
    let first = [confirm_select(1), publish(1, "k", Some("op1"), b"x", 8)].concat();
    let (to_server, to_client) =
        if from_server { (vec![], send.clone()) } else { (send.clone(), vec![]) };
    let (upstream, server) = scripted(vec![
        (hello.clone(), tune.clone()),
        (first.clone(), heartbeat()),
        (to_server.clone(), to_client.clone()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    assert_eq!(exchange(&mut client, &hello, &tune).await, tune);
    assert_eq!(exchange(&mut client, &first, &heartbeat()).await, heartbeat());
    let got = exchange(&mut client, &to_server, &to_client).await;
    assert_eq!(got, to_client, "bytes still pass");
    // After failing open, later bytes pass in both directions and are not recorded.
    let later = publish(1, "later", None, b"y", 8);
    client.write_all(&later).await.unwrap();
    drop(client);
    let upstream_got = server.await.unwrap();
    assert_eq!(upstream_got[2], to_server);
    assert_eq!(upstream_got[3], later);
    assert_eq!(stats.snapshot().fail_open, 1);
    assert_eq!(amqp_effects(&hub), []);
    assert_eq!(hub.settled_open_calls().await, 0, "the pending publish was released");
}

#[tokio::test]
async fn fail_open_on_consume_get_tx_and_deliver() {
    fails_open(amqp_method(1, 60, 20, &[0, 0, 1, b'q', 0, 0, 0, 0, 0, 0, 0]), false).await;
    fails_open(amqp_method(1, 60, 70, &[0, 0, 1, b'q', 0]), false).await;
    fails_open(amqp_method(1, 90, 10, &[]), false).await;
    fails_open(amqp_method(1, 60, 60, &[0; 12]), true).await;
    fails_open(amqp_method(1, 60, 50, &[0; 12]), true).await;
}

#[tokio::test]
async fn fail_open_on_oversized_and_malformed_frames() {
    let too_big = u32::try_from(MAX_FRAME_BYTES + 1).unwrap();
    fails_open([&[METHOD, 0, 1][..], &too_big.to_be_bytes(), b"abc"].concat(), false).await;
    let mut bad_end = amqp_method(1, 50, 10, &[0, 0, 0, 0]);
    *bad_end.last_mut().unwrap() = 0x00;
    fails_open(bad_end, false).await;
    fails_open(vec![9, 0, 1, 0, 0, 0, 0, 0xCE], false).await;
    // A content header that declares a body over the limit.
    let huge =
        [&60u16.to_be_bytes()[..], &[0, 0], &(MAX_FRAME_BYTES as u64 + 1).to_be_bytes(), &[0, 0]]
            .concat();
    let send = [publish_method(1, "ex", "k"), encode_amqp_frame(HEADER, 1, &huge)].concat();
    fails_open(send, false).await;
    // A body frame beyond the declared size.
    let send = [
        publish_method(1, "ex", "k"),
        content_header(1, 1, &[]),
        encode_amqp_frame(BODY, 1, b"too long"),
    ]
    .concat();
    fails_open(send, false).await;
}

/// Reads the broker's Start and answers the handshake up to Open, on a replay connection.
async fn replay_open(client: &mut TcpStream) {
    client.write_all(AMQP_HEADER).await.unwrap();
    let (channel, class, method, args) = read_method(client).await;
    assert_eq!((channel, class, method), (0, 10, 10));
    assert_eq!(args[..2], [0, 9]);
    let props_len = u32::from_be_bytes(args[2..6].try_into().unwrap()) as usize;
    let props = &args[6..6 + props_len];
    let pairs = decode_amqp_headers(props).unwrap();
    assert_eq!(pairs[0], ("product".into(), "reproit".into()));
    assert_eq!(pairs[1], ("version".into(), "4.0.0".into()));
    assert_eq!(pairs[2], ("capabilities".into(), "[table]".into()));
    for name in ["publisher_confirms", "basic.nack", "per_consumer_qos"] {
        assert!(props.windows(name.len()).any(|w| w == name.as_bytes()), "{name}");
    }
    let tail = &args[6 + props_len..];
    assert_eq!(&tail[4..18], b"PLAIN AMQPLAIN");
    assert_eq!(&tail[22..], b"en_US");
    client.write_all(&start_ok("u", "p")).await.unwrap();
    let (_, class, method, args) = read_method(client).await;
    assert_eq!((class, method), (10, 30));
    assert_eq!(args, [&2047u16.to_be_bytes()[..], &131_072u32.to_be_bytes(), &[0, 0]].concat());
    client.write_all(&amqp_method(0, 10, 31, &[0; 8])).await.unwrap();
    client.write_all(&amqp_method(0, 10, 40, &[0, 0, 0])).await.unwrap();
    assert_eq!(read_method(client).await, (0, 10, 41, vec![0]));
    client.write_all(&amqp_method(5, 20, 10, &[0])).await.unwrap();
    assert_eq!(read_method(client).await, (5, 20, 11, vec![0, 0, 0, 0]));
}

fn recorded_hub(channel: u16, key: &str, ack: bool) -> (Arc<FakeHub>, Call) {
    let call = call(key);
    let hub = Arc::new(FakeHub::default());
    let wire = Body::from_bytes(&confirm_frame(channel, 41, ack));
    hub.answer(&call, Replayed::Recorded(Reply::Amqp { wire }));
    (hub, call)
}

#[tokio::test]
async fn replay_handshake_declarations_and_confirms_use_the_current_tag() {
    let (hub, _) = recorded_hub(1, "ok", true);
    let nack = Body::from_bytes(&confirm_frame(1, 7, false));
    hub.answer(&call("nack"), Replayed::Recorded(Reply::Amqp { wire: nack }));
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    replay_open(&mut client).await;

    let declare = amqp_method(5, 50, 10, &[&[0u8, 0][..], &shortstr(""), &[0], &[0; 4]].concat());
    client.write_all(&declare).await.unwrap();
    let (_, class, method, args) = read_method(&mut client).await;
    assert_eq!((class, method), (50, 11));
    assert_eq!(args[1..=args[0] as usize], *b"amq.gen-reproit-1");
    assert_eq!(args[args[0] as usize + 1..], [0; 8]);
    // no-wait declare: no reply. The next reply is the queue bind.
    let nowait =
        amqp_method(5, 50, 10, &[&[0u8, 0][..], &shortstr("q"), &[0x10], &[0; 4]].concat());
    client.write_all(&nowait).await.unwrap();
    let bind = [&[0u8, 0][..], &shortstr("q"), &shortstr("ex"), &shortstr("k"), &[0], &[0; 4]];
    client.write_all(&amqp_method(5, 50, 20, &bind.concat())).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 50, 21, vec![]));
    let x = [&[0u8, 0][..], &shortstr("x")].concat();
    let cases = [
        ((40, 10), [x.clone(), shortstr("direct"), vec![0, 0, 0, 0, 0]].concat(), 11),
        ((40, 20), [x.clone(), vec![0]].concat(), 21),
        ((50, 30), [x.clone(), vec![0]].concat(), 31),
        ((50, 40), [x.clone(), vec![0]].concat(), 41),
    ];
    for (id, args, reply) in cases {
        client.write_all(&amqp_method(5, id.0, id.1, &args)).await.unwrap();
        let got = read_method(&mut client).await;
        assert_eq!((got.1, got.2), (id.0, reply), "{id:?}");
    }
    client.write_all(&amqp_method(5, 60, 10, &[0; 7])).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 60, 11, vec![]));
    client.write_all(&amqp_method(5, 60, 70, &[0, 0, 1, b'q', 0])).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 60, 72, vec![0]));
    let consume = [&[0u8, 0][..], &shortstr("q"), &shortstr("ct"), &[0], &[0; 4]].concat();
    client.write_all(&amqp_method(5, 60, 20, &consume)).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 60, 21, shortstr("ct")));

    // Without confirm mode a publish gets no reply: the heartbeat-free next reply is the select.
    client.write_all(&publish(5, "ok", None, b"x", 8)).await.unwrap();
    client.write_all(&confirm_select(5)).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 85, 11, vec![]));
    client.write_all(&publish(5, "ok", None, b"x", 8)).await.unwrap();
    client.write_all(&publish(5, "nack", None, b"x", 8)).await.unwrap();
    for (tag, ack) in [(1, true), (2, false)] {
        let (_, class, method, args) = read_method(&mut client).await;
        assert_eq!((class, method), (60, if ack { 80 } else { 120 }));
        assert_eq!(args[..8], u64::to_be_bytes(tag));
    }
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.divergent_replies), (0, 3, 0));

    client.write_all(&amqp_method(5, 20, 40, &[0; 6])).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 20, 41, vec![]));
    client.write_all(&amqp_method(0, 10, 50, &[0; 6])).await.unwrap();
    assert_eq!(read_method(&mut client).await, (0, 10, 51, vec![]));
    assert!(closed(&mut client).await);
}

#[tokio::test]
async fn replay_diverges_answers_faults_and_refuses_unknown_methods() {
    let hub = Arc::new(FakeHub::default());
    let refuse = call("refuse");
    hub.answer(&refuse, Replayed::Answer(Answer::Publish { ack: false }));
    let accept = call("accept");
    hub.answer(&accept, Replayed::Answer(Answer::Publish { ack: true }));
    let fault = call("fault");
    let boom = Answer::Fault { protocol: Protocol::Amqp, fault: Fault::Timeout { after_ms: 1 } };
    hub.answer(&fault, Replayed::Answer(boom));
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    replay_open(&mut client).await;
    client.write_all(&confirm_select(5)).await.unwrap();
    assert_eq!(read_method(&mut client).await, (5, 85, 11, vec![]));
    for (key, want) in [("accept", 80), ("refuse", 120), ("missing", 120)] {
        client.write_all(&publish(5, key, None, b"x", 8)).await.unwrap();
        let (_, class, method, _) = read_method(&mut client).await;
        assert_eq!((class, method), (60, want), "{key}");
    }
    assert_eq!(stats.snapshot().divergent_replies, 1);
    client.write_all(&amqp_method(5, 60, 90, &[0; 9])).await.unwrap();
    client.write_all(&amqp_method(5, 70, 10, &[])).await.unwrap();
    let (channel, class, method, args) = read_method(&mut client).await;
    assert_eq!((channel, class, method), (0, 10, 50));
    assert_eq!(args[..2], 540u16.to_be_bytes());
    assert!(closed(&mut client).await);

    let (mut client, _) = connect(Mode::Replay, &hub).await;
    replay_open(&mut client).await;
    client.write_all(&publish(5, "fault", None, b"x", 8)).await.unwrap();
    assert!(closed(&mut client).await, "a fault closes without a reply");
}

fn call(key: &str) -> Call {
    Call::Amqp {
        exchange: "ex".into(),
        routing_key: key.into(),
        headers: vec![],
        body: Body::from_bytes(b"x"),
    }
}
