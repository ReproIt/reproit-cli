//! Valid frames of every protocol with the value that their parser must give, and the checks
//! that hold for any bytes: a cut frame is never a frame, and split input changes nothing.

use std::fmt::Debug;

use reproit_proxy::kafka_codec::{frame, with_size};
use reproit_proxy::mongo_wire::{Header, OP_MSG, encode_op_msg, mongo_message};
use reproit_proxy::mssql_codec::{Message, encode_message, mssql_message};
use reproit_proxy::{
    BodyKind, ClientFrame, Delivery, MAX_FRAME_BYTES, Packet, Parsed, PgFrame, Publish, ReplyFrame,
    RequestHead, ResponseHead, ServerFrame, Start, Startup, amqp_codec, decode_chunked,
    encode_delivery, encode_msg, encode_packet, mysql_packet, parse_client, parse_command,
    parse_request_head, parse_response_head, parse_server, pg_frame, reply_frame,
    request_body_kind, sniff_start, startup_frame,
};

use crate::common::{encode_command, pg_startup};
use crate::dst::Rng;

type Frame = (Vec<u8>, String);
type Got = Result<Option<(String, usize)>, ()>;

fn shown<T: Debug>(parsed: Parsed<T>) -> Got {
    parsed.map(|found| found.map(|(frame, used)| (format!("{frame:?}"), used))).map_err(drop)
}

/// Each parser of a byte stream with a maker of valid frames for it.
type Protocol = (&'static str, fn(&[u8]) -> Got, fn(&mut Rng) -> Frame);
const PROTOCOLS: &[Protocol] = &[
    ("postgres startup", |b| shown(startup_frame(b)), pg_first),
    ("postgres", |b| shown(pg_frame(b)), pg),
    ("mysql", |b| shown(mysql_packet(b)), mysql),
    ("mssql", |b| shown(mssql_message(b)), mssql),
    ("mongo", |b| shown(mongo_message(b)), mongo),
    ("redis reply", |b| shown(reply_frame(b)), redis_reply),
    ("redis command", |b| shown(parse_command(b)), redis_command),
    ("nats client", |b| shown(parse_client(b)), nats_client),
    ("nats server", |b| shown(parse_server(b)), nats_server),
    ("amqp", |b| shown(amqp_codec::amqp_frame(b)), amqp),
    ("kafka", |b| shown(frame(b)), kafka),
    ("http request", |b| shown(parse_request_head(b)), http_request),
    ("http response", |b| shown(parse_response_head(b)), http_response),
    ("http chunked", |b| shown(decode_chunked(b)), chunked),
];

fn parser(name: &str) -> fn(&[u8]) -> Got {
    PROTOCOLS.iter().find(|protocol| protocol.0 == name).unwrap().1
}

pub fn blob(rng: &mut Rng) -> Vec<u8> {
    let len = *rng.pick(&[0, 1, 5, 17, 60]);
    if rng.chance(50) { rng.bytes(len) } else { rng.text("a\r\n\0:$*0 ", len).into_bytes() }
}

fn pg_first(rng: &mut Rng) -> Frame {
    let code = *rng.pick(&[80_877_103, 80_877_104, 80_877_102, 196_608]);
    let wire = pg_startup(code, &blob(rng));
    let packet = match code {
        80_877_103 => Startup::Ssl,
        80_877_104 => Startup::GssEnc,
        80_877_102 => Startup::Cancel(wire.clone()),
        _ => Startup::Message(wire.clone()),
    };
    (wire, format!("{packet:?}"))
}

fn pg(rng: &mut Rng) -> Frame {
    let frame = PgFrame { tag: *rng.pick(b"QPBDESCRTZ"), body: blob(rng) };
    (encode_msg(frame.tag, &frame.body), format!("{frame:?}"))
}

fn mysql(rng: &mut Rng) -> Frame {
    let packet = Packet { seq: rng.bytes(1)[0], payload: blob(rng) };
    (encode_packet(packet.seq, &packet.payload), format!("{packet:?}"))
}

/// A message in packets of any size, which a client may send and `encode_message` never does.
fn mssql(rng: &mut Rng) -> Frame {
    let kind = *rng.pick(&[1u8, 3, 4, 6, 14, 16, 18]);
    let reset_bits = *rng.pick(&[0u8, 0x08, 0x10]);
    let (mut wire, mut payload, mut packet_len) = (Vec::new(), Vec::new(), 0);
    let count = rng.between(1, 4);
    for i in 1..=count {
        let part = blob(rng);
        let len = part.len() + 8;
        packet_len = packet_len.max(len);
        let status = u8::from(i == count) | if i == 1 { reset_bits } else { 0 };
        wire.extend([kind, status]);
        wire.extend(u16::try_from(len).unwrap().to_be_bytes());
        wire.extend(rng.bytes(4));
        wire.extend_from_slice(&part);
        payload.extend(part);
    }
    (wire, format!("{:?}", Message { kind, payload, packet_len, reset_bits }))
}

fn mongo(rng: &mut Rng) -> Frame {
    let [request_id, response_to] = [1, 2].map(|n| n * i32::from(rng.bytes(1)[0]));
    let head = Header { request_id, response_to, op_code: OP_MSG };
    (encode_op_msg(head, 0, &blob(rng), &[]), format!("{head:?}"))
}

fn redis_value(rng: &mut Rng, depth: usize) -> Vec<u8> {
    let line = |rng: &mut Rng| {
        let kind = *rng.pick(&["+OK", "-ERR no", ":-12", "_", ",1.5", "#t", "(123", "$-1", "*-1"]);
        format!("{kind}\r\n").into_bytes()
    };
    if depth == 0 || rng.chance(40) {
        if rng.chance(50) {
            return line(rng);
        }
        let (kind, data) = (*rng.pick(&['$', '!', '=']), blob(rng));
        return [format!("{kind}{}\r\n", data.len()).as_bytes(), &data, b"\r\n"].concat();
    }
    let (kind, count) = (*rng.pick(&['*', '~', '%', '|']), rng.between(0, 3));
    let mut out = format!("{kind}{count}\r\n").into_bytes();
    // A map and an attribute hold pairs, and a value follows an attribute.
    let values = match kind {
        '%' => 2 * count,
        '|' => 2 * count + 1,
        _ => count,
    };
    (0..values).for_each(|_| out.extend(redis_value(rng, depth - 1)));
    out
}

fn redis_reply(rng: &mut Rng) -> Frame {
    if rng.chance(80) {
        return (redis_value(rng, 3), format!("{:?}", ReplyFrame::Reply));
    }
    let wire = [b">2\r\n", &redis_value(rng, 1)[..], &redis_value(rng, 1)].concat();
    (wire, format!("{:?}", ReplyFrame::Push))
}

fn redis_command(rng: &mut Rng) -> Frame {
    if rng.chance(20) {
        let args = [b"GET".to_vec(), rng.text("abc", 3).into_bytes()];
        return ([&args[0], &b" "[..], &args[1], b"\r\n"].concat(), format!("{args:?}"));
    }
    let args: Vec<Vec<u8>> = (0..rng.between(0, 4)).map(|_| blob(rng)).collect();
    let borrowed: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
    (encode_command(&borrowed), format!("{args:?}"))
}

fn nats_headers(rng: &mut Rng) -> Vec<u8> {
    let value = rng.text("ab:/* ", 6);
    if rng.chance(50) { vec![] } else { format!("NATS/1.0\r\nx: {value}\r\n\r\n").into_bytes() }
}

fn nats_client(rng: &mut Rng) -> Frame {
    let subject = rng.text("ab.", 5);
    let (text, frame) = match rng.below(6) {
        0 => ("ping\r\n".to_owned(), ClientFrame::Ping),
        1 => {
            let verbose = rng.chance(50);
            let json = format!(r#"{{"user":"\"{{é","x":{{"verbose":true}},"verbose":{verbose}}}"#);
            (format!("CONNECT {json}\r\n"), ClientFrame::Connect { verbose })
        }
        2 => (format!("SUB {subject} 7\r\n"), ClientFrame::Sub { subject, sid: "7".into() }),
        3 => ("UNSUB 7 1\r\n".into(), ClientFrame::Unsub { sid: "7".into(), limited: true }),
        _ => {
            let (header_block, payload) = (nats_headers(rng), blob(rng));
            let reply_to = rng.chance(50).then(|| "_INBOX.1".to_owned());
            let reply = reply_to.as_ref().map(|to| format!("{to} ")).unwrap_or_default();
            let (header, total) = (header_block.len(), header_block.len() + payload.len());
            let line = if header == 0 {
                format!("PUB {subject} {reply}{total}\r\n")
            } else {
                format!("HPUB {subject} {reply}{header} {total}\r\n")
            };
            let wire = [line.as_bytes(), &header_block, &payload, b"\r\n"].concat();
            let publish = Publish { subject, reply_to, header_block, payload };
            return (wire, format!("{:?}", ClientFrame::Pub(publish)));
        }
    };
    (text.into_bytes(), format!("{frame:?}"))
}

fn nats_server(rng: &mut Rng) -> Frame {
    let (text, frame) = match rng.below(6) {
        0 => ("PONG\r\n", ServerFrame::Pong),
        1 => ("+OK\r\n", ServerFrame::Ok),
        2 => ("-ERR 'Unknown'\r\n", ServerFrame::Err),
        3 => (
            "INFO {\"a\":[\"tls_required\"],\"tls_required\":true}\r\n",
            ServerFrame::Info { tls_required: true },
        ),
        _ => {
            let (header_block, payload) = (nats_headers(rng), blob(rng));
            let (subject, sid) = (rng.text("ab.", 5), "9".to_owned());
            let reply_to = rng.chance(50).then(|| "_INBOX.1".to_owned());
            let wire =
                encode_delivery(&subject, &sid, reply_to.as_deref(), &header_block, &payload);
            let delivery = Delivery { subject, sid, reply_to, header_block, payload };
            return (wire, format!("{:?}", ServerFrame::Msg(delivery)));
        }
    };
    (text.as_bytes().to_vec(), format!("{frame:?}"))
}

fn amqp(rng: &mut Rng) -> Frame {
    let payload = blob(rng);
    let (kind, channel) = (*rng.pick(&[1u8, 2, 3, 8]), u16::from(rng.bytes(1)[0]));
    let frame = amqp_codec::AmqpFrame { kind, channel, payload: &payload };
    (amqp_codec::encode_amqp_frame(kind, channel, &payload), format!("{frame:?}"))
}

fn kafka(rng: &mut Rng) -> Frame {
    let body = blob(rng);
    (with_size(&body), format!("{body:?}"))
}

/// Header lines and what they parse to, sometimes as many as the parser takes.
fn http_headers(rng: &mut Rng) -> (String, Vec<(String, String)>) {
    let count = if rng.chance(3) { rng.between(120, 128) } else { rng.between(0, 5) };
    let headers: Vec<_> =
        (0..count).map(|i| (format!("X-{i}"), format!("v{}é", rng.text("ab ,;=\"", 6)))).collect();
    let line = |(name, value): &(String, String)| format!("{name}: {value}\r\n");
    (headers.iter().map(line).collect::<Vec<_>>().concat(), headers)
}

fn http_request(rng: &mut Rng) -> Frame {
    let (lines, headers) = http_headers(rng);
    let (method, version) = (*rng.pick(&["GET", "POST", "PATCH", "X"]), u8::from(rng.chance(80)));
    let target = format!("http://h/{}", rng.text("ab?&%", 5));
    let wire = format!("{method} {target} HTTP/1.{version}\r\n{lines}\r\n").into_bytes();
    (wire, format!("{:?}", RequestHead { method: method.into(), target, version, headers }))
}

fn http_response(rng: &mut Rng) -> Frame {
    let (lines, headers) = http_headers(rng);
    let (status, version) = (*rng.pick(&[100u16, 101, 200, 204, 599]), u8::from(rng.chance(80)));
    let wire = format!("HTTP/1.{version} {status} Fine\r\n{lines}\r\n").into_bytes();
    (wire, format!("{:?}", ResponseHead { status, version, headers }))
}

/// `body` in chunks, with extensions and trailers.
pub fn encode_chunks(rng: &mut Rng, body: &[u8]) -> Vec<u8> {
    let (mut out, mut rest) = (Vec::new(), body);
    while !rest.is_empty() {
        let (part, tail) = rest.split_at(rng.between(1, rest.len()));
        let extension = *rng.pick(&["", "", ";a=b", " ;x"]);
        let size = if rng.chance(50) {
            format!("{:x}", part.len())
        } else {
            format!("{:03X}", part.len())
        };
        out.extend([format!("{size}{extension}\r\n").as_bytes(), part, b"\r\n"].concat());
        rest = tail;
    }
    out.extend(rng.pick(&[&b"0\r\n\r\n"[..], b"000;z\r\nX-Sum: 1\r\n\r\n"]).iter());
    out
}

fn chunked(rng: &mut Rng) -> Frame {
    let body = blob(rng);
    (encode_chunks(rng, &body), format!("{body:?}"))
}

/// Changes `bytes` in one to three places.
pub fn mutate(rng: &mut Rng, bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    for _ in 0..rng.between(1, 3) {
        let at = rng.below(out.len() + 1);
        let end = rng.between(at, out.len().min(at + 8));
        match rng.below(6) {
            0 => out.truncate(at),
            1 => drop(out.drain(at..end)),
            2 => {
                let extra =
                    rng.pick(&[&b"\r\n"[..], b"\0", b"-1", b"+", b"9", b"\n", b" "]).to_vec();
                drop(out.splice(at..at, extra));
            }
            3 => {
                let copy = out[at..end].to_vec();
                drop(out.splice(at..at, copy));
            }
            // Lengths sit in these bytes, and the ends of their range find missing checks.
            4 => {
                let value = *rng.pick(&[0u8, 1, 0x7F, 0x80, 0xFE, 0xFF]);
                out[at..end].fill(value);
            }
            _ => out[at..end].iter_mut().for_each(|b| *b ^= 1 << rng.below(8)),
        }
    }
    out
}

/// The places to cut `len` bytes: all of them, or some with both ends.
pub fn cuts(rng: &mut Rng, len: usize) -> Vec<usize> {
    if len <= 48 {
        return (0..len).collect();
    }
    let ends = (0..6).chain(len - 6..len);
    ends.chain((0..24).map(|_| rng.below(len)).collect::<Vec<_>>()).collect()
}

/// A prefix of `buf` gives nothing or what `buf` gives, and less than the frame gives nothing.
/// So it does not matter how the bytes arrive.
fn assert_stable(name: &str, parse: fn(&[u8]) -> Got, buf: &[u8], cuts: &[usize]) {
    let whole = parse(buf);
    let used = whole.as_ref().ok().and_then(Option::as_ref).map(|(_, used)| *used);
    assert!(used.is_none_or(|used| (1..=buf.len()).contains(&used)), "{name}: used {used:?}");
    for &cut in cuts.iter().chain(&used) {
        let part = parse(&buf[..cut]);
        let enough = used.is_some_and(|used| cut >= used);
        let same = part == whole || part == Ok(None) && !enough;
        assert!(
            same && (enough || used.is_none() || part == Ok(None)),
            "{name}: {cut} bytes of \
            {:?} gave {part:?}, and all gave {whole:?}",
            buf[..buf.len().min(400)].escape_ascii().to_string()
        );
    }
}

/// Reads frames as a connection does: `sizes` new bytes at a time.
fn feed(
    parse: fn(&[u8]) -> Got,
    wire: &[u8],
    mut size: impl FnMut() -> usize,
) -> (Vec<String>, bool) {
    let (mut frames, mut at, mut end) = (Vec::new(), 0, 0);
    while end < wire.len() {
        end = wire.len().min(end + size());
        loop {
            match parse(&wire[at..end]) {
                Ok(Some((frame, used))) => {
                    frames.push(frame);
                    at += used;
                }
                Ok(None) => break,
                Err(()) => return (frames, false),
            }
        }
    }
    (frames, true)
}

pub fn check(rng: &mut Rng) {
    for &(name, parse, make) in PROTOCOLS {
        let (wire, expected) = make(rng);
        assert_eq!(parse(&wire), Ok(Some((expected.clone(), wire.len()))), "{name}");
        assert_stable(name, parse, &wire, &(0..wire.len()).collect::<Vec<_>>());
        let (next, second) = make(rng);
        let both = [wire.clone(), next].concat();
        // The first frame ends where it ends, whatever follows it.
        assert_eq!(parse(&both), Ok(Some((expected.clone(), wire.len()))), "{name}");
        assert_eq!(
            feed(parse, &both, || rng.between(1, 9)),
            (vec![expected, second], true),
            "{name}"
        );
        let changed = mutate(rng, &both);
        assert_stable(name, parse, &changed, &cuts(rng, changed.len()));
        assert_eq!(
            feed(parse, &changed, || rng.between(1, 30)),
            feed(parse, &changed, || usize::MAX / 2),
            "{name}"
        );
        let len = rng.between(0, 40);
        let random = rng.bytes(len);
        assert_stable(name, parse, &random, &cuts(rng, len));
    }
    sniff(rng);
    corrupt(rng);
    if rng.chance(3) {
        limits(rng);
    }
}

/// `sniff_start` uses no bytes, so it has a check of its own.
fn sniff(rng: &mut Rng) {
    let entries = rng.between(0, 3);
    let mut wire = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0".to_vec();
    wire.extend([u8::try_from(entries * 6).unwrap(), 4, 0, 0, 0, 0, 0]);
    (0..entries).for_each(|_| wire.extend([0, 3, 0, 0, 0, 100]));
    let start = |buf: &[u8]| sniff_start(buf).unwrap();
    assert_eq!(start(&wire), Some((Start::Http2, 0)));
    assert!((3..wire.len()).all(|cut| start(&wire[..cut]).is_none()));
    let changed = mutate(rng, &wire);
    let whole = start(&changed);
    assert!((0..changed.len()).all(|cut| start(&changed[..cut]).is_none_or(|s| Some(s) == whole)));
}

/// Changes that a protocol can detect must be errors, or a capture holds a wrong value.
fn corrupt(rng: &mut Rng) {
    let bad_length = *rng.pick(&["+3", "-3", "0x3", "3 3", "", "3,4", "99999999999999999999"]);
    let refused = |name: &str, got: Got| assert_eq!(got, Err(()), "{name} with {bad_length:?}");
    refused("chunk", shown(decode_chunked(format!("{bad_length}\r\nabc\r\n0\r\n\r\n").as_bytes())));
    refused("chunk end", shown(decode_chunked(b"3\r\nabcd\r\n0\r\n\r\n")));
    refused("resp", shown(reply_frame(format!("${bad_length}\r\nabc\r\n").as_bytes())));
    refused("resp end", shown(reply_frame(b"$3\r\nabcd\r\n")));
    refused("command", shown(parse_command(format!("*1\r\n${bad_length}\r\nabc\r\n").as_bytes())));
    refused("nats", shown(parse_client(format!("PUB a b {bad_length}\r\nabc\r\n").as_bytes())));
    refused("nats end", shown(parse_client(b"PUB a 3\r\nabcd\r\n")));
    let (mut wire, _) = amqp(rng);
    *wire.last_mut().unwrap() ^= 1 << rng.below(8);
    refused("amqp end", shown(amqp_codec::amqp_frame(&wire)));
    let kind = |pairs: &[(&str, &str)]| {
        let headers: Vec<_> = pairs.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect();
        request_body_kind(&headers).map_err(drop)
    };
    assert_eq!(kind(&[("Content-Length", bad_length)]), Err(()), "{bad_length:?}");
    assert_eq!(kind(&[("content-length", "3"), ("Content-Length", "4")]), Err(()));
    assert_eq!(kind(&[("content-length", "3"), ("Content-Length", "3")]), Ok(BodyKind::Length(3)));
    let coding = *rng.pick(&["gzip", "identity", "chunked", "gzip, chunked"]);
    assert_eq!(kind(&[("Transfer-Encoding", "chunked"), ("transfer-encoding", coding)]), Err(()));
}

/// Lines and messages at the limits, where the whole input and split input can differ.
fn limits(rng: &mut Rng) {
    const HEAD: usize = 64 * 1024;
    let size = rng.between(HEAD - 2, HEAD + 2);
    let near: Vec<usize> = (size - 3..size + 2).collect();
    let head =
        |first: &str| format!("{first}\r\nx: {}\r\n\r\n", "a".repeat(size - first.len() - 9));
    for (name, parse, text) in [
        ("long request", parser("http request"), head("GET / HTTP/1.1")),
        ("long response", parser("http response"), head("HTTP/1.1 200 OK")),
        // The limit of NATS is for the line without its end.
        ("long nats line", parser("nats client"), format!("CONNECT {}\r\n", "a".repeat(size - 8))),
    ] {
        let wire = [text.as_bytes(), b"rest"].concat();
        assert_eq!(parse(&wire).is_ok(), size <= HEAD, "{name} of {size}");
        assert_stable(name, parse, &wire, &near);
    }
    let payload = rng.bytes(1).repeat(rng.between(130_000, 140_000));
    let wire = encode_message(1, &payload, 512, 0x08);
    assert_eq!(mssql_message(&wire).unwrap().unwrap().0.payload, payload);
    let resets = wire.chunks(512).filter(|packet| packet[1] & 0x18 != 0).count();
    assert_eq!(resets, 1, "only the first packet resets the connection");
}

/// Each length field takes the limit and refuses one byte more, before that byte arrives.
#[test]
fn a_declared_length_over_the_limit_is_refused() {
    // A name, its parser, and the first bytes of a frame of a given length.
    type Limit = (&'static str, fn(&[u8]) -> Got, fn(usize) -> Vec<u8>);
    let heads: [Limit; 8] = [
        ("postgres", parser("postgres"), |n| [&b"D"[..], &be(n)].concat()),
        ("mysql", parser("mysql"), |n| [&le(n)[..3], &[0]].concat()),
        ("mongo", parser("mongo"), |n| le(n).to_vec()),
        ("redis", parser("redis reply"), |n| format!("${n}\r\n").into_bytes()),
        ("nats", parser("nats client"), |n| format!("PUB a {n}\r\n").into_bytes()),
        ("amqp", parser("amqp"), |n| [&[3, 0, 0][..], &be(n)].concat()),
        ("kafka", parser("kafka"), |n| be(n).to_vec()),
        (
            "http",
            |b| {
                let length = String::from_utf8(b.to_vec()).unwrap();
                request_body_kind(&[("content-length".into(), length)]).map(|_| None).map_err(drop)
            },
            |n| n.to_string().into_bytes(),
        ),
    ];
    for (name, parse, head) in heads {
        assert_eq!(parse(&head(MAX_FRAME_BYTES)), Ok(None), "{name}");
        assert_eq!(parse(&head(MAX_FRAME_BYTES + 1)), Err(()), "{name}");
    }
}

fn be(n: usize) -> [u8; 4] {
    u32::try_from(n).unwrap().to_be_bytes()
}

fn le(n: usize) -> [u8; 4] {
    u32::try_from(n).unwrap().to_le_bytes()
}
