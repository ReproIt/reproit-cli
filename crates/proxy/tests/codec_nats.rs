//! NATS framing, publish capture, fail open, and replay over real sockets.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, exchange, scripted, start};
use reproit_proxy::{
    Attribution, ClientFrame, Mode, NatsProxy, Replayed, ServerFrame, Stats, encode_delivery,
    parse_client, parse_server, subject_matches,
};
use reproit_record::{Answer, Body, Call, Fault, Protocol, Reply};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

const HEADERS: &str = "NATS/1.0\r\nreproit-op: op1\r\nX-Other:  v \r\n\r\n";

fn publish_frame(subject: &str, reply: Option<&str>, headers: &str, payload: &str) -> Vec<u8> {
    let reply = reply.map(|r| format!("{r} ")).unwrap_or_default();
    let line = if headers.is_empty() {
        format!("PUB {subject} {reply}{}\r\n", payload.len())
    } else {
        format!("HPUB {subject} {reply}{} {}\r\n", headers.len(), headers.len() + payload.len())
    };
    format!("{line}{headers}{payload}\r\n").into_bytes()
}

fn nats_call(subject: &str, payload: &str, request: bool) -> Call {
    Call::Nats {
        subject: subject.into(),
        headers: vec![],
        payload: Body::from_bytes(payload.as_bytes()),
        request,
    }
}

async fn connect(mode: Mode, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(NatsProxy { mode }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
}

async fn read_line(client: &mut TcpStream) -> String {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        line.push(client.read_u8().await.unwrap());
    }
    String::from_utf8(line).unwrap()
}

#[test]
fn client_frames() {
    let (frame, used) = parse_client(b"ping\r\nrest").unwrap().unwrap();
    assert_eq!((frame, used), (ClientFrame::Ping, 6));
    let connect = b"CONNECT {\"verbose\": true, \"pass\":\"x\"}\r\n";
    let (frame, used) = parse_client(connect).unwrap().unwrap();
    assert_eq!((frame, used), (ClientFrame::Connect { verbose: true }, connect.len()));
    let nested = b"CONNECT {\"auth\":{\"verbose\":true},\"verbose\":false}\r\n";
    let (frame, _) = parse_client(nested).unwrap().unwrap();
    assert_eq!(frame, ClientFrame::Connect { verbose: false });

    let sub = |frame: &[u8]| parse_client(frame).unwrap().unwrap().0;
    let want = ClientFrame::Sub { subject: "a.b".into(), sid: "7".into() };
    assert_eq!(sub(b"SUB a.b 7\r\n"), want);
    assert_eq!(sub(b"sub a.b workers 7\r\n"), want);
    assert_eq!(sub(b"UNSUB 7\r\n"), ClientFrame::Unsub { sid: "7".into(), limited: false });
    assert_eq!(sub(b"UNSUB 7 1\r\n"), ClientFrame::Unsub { sid: "7".into(), limited: true });

    let ClientFrame::Pub(p) = sub(b"PUB a.b 5\r\nhello\r\n") else { panic!("not a publish") };
    assert_eq!((p.subject.as_str(), p.reply_to, p.payload), ("a.b", None, b"hello".to_vec()));
    assert_eq!(p.header_block, b"");
    let hpub = publish_frame("a.b", Some("_INBOX.x.1"), HEADERS, "hi");
    let (frame, used) = parse_client(&hpub).unwrap().unwrap();
    let ClientFrame::Pub(p) = frame else { panic!("not a publish") };
    assert_eq!(used, hpub.len());
    assert_eq!(p.reply_to.as_deref(), Some("_INBOX.x.1"));
    assert_eq!(p.payload, b"hi");
    assert_eq!(p.headers(), [("reproit-op".into(), "op1".into()), ("X-Other".into(), "v".into())]);
    assert_eq!(p.op_tag(), Some("op1".to_owned().try_into().unwrap()));
    // The SDK gives the op ID as `tagSql("")`, so that form tags a publish too.
    let tagged = "NATS/1.0\r\nX-Reproit-Op: /*reproit:op2*/ \r\n\r\n";
    let hpub = publish_frame("a.b", None, tagged, "hi");
    let ClientFrame::Pub(p) = parse_client(&hpub).unwrap().unwrap().0 else { panic!("not pub") };
    assert_eq!(p.op_tag(), Some("op2".to_owned().try_into().unwrap()));
}

#[test]
fn partial_and_bad_frames() {
    for partial in [&b""[..], b"PIN", b"PUB a 5\r\nhel", b"PUB a 5\r\nhello\r", b"HPUB a 3 9\r\n"] {
        assert_eq!(parse_client(partial).unwrap(), None, "{partial:?}");
    }
    for bad in [&b"BOGUS\r\n"[..], b"PUB a\r\n", b"PUB a x\r\n", b"PUB a 1\r\nabc\r\n", b"\r\n"] {
        assert!(parse_client(bad).is_err(), "{bad:?}");
    }
    // A header block must start with the version and end with a blank line.
    assert!(parse_client(b"HPUB a 3 3\r\nabc\r\n").is_err());
    assert!(parse_client(b"HPUB a 9 3\r\nabc\r\n").is_err());
    assert!(parse_client(b"PUB a 4194305\r\n").is_err());
    assert!(parse_client(&vec![b'x'; 70_000]).is_err());
}

#[test]
fn server_frames() {
    let info = b"INFO {\"server_id\":\"x\",\"tls_required\":true}\r\n";
    assert_eq!(parse_server(info).unwrap().unwrap().0, ServerFrame::Info { tls_required: true });
    let plain = b"INFO {\"tls_required\":false,\"tls_available\":true}\r\n";
    assert_eq!(parse_server(plain).unwrap().unwrap().0, ServerFrame::Info { tls_required: false });
    assert_eq!(parse_server(b"+OK\r\n").unwrap().unwrap(), (ServerFrame::Ok, 5));
    assert_eq!(parse_server(b"-ERR 'x'\r\n").unwrap().unwrap().0, ServerFrame::Err);

    let msg = encode_delivery("a.b", "3", Some("r.1"), b"", b"hi");
    assert_eq!(msg, b"MSG a.b 3 r.1 2\r\nhi\r\n");
    let ServerFrame::Msg(m) = parse_server(&msg).unwrap().unwrap().0 else { panic!("no msg") };
    assert_eq!(
        (m.subject.as_str(), m.sid.as_str(), m.reply_to.as_deref()),
        ("a.b", "3", Some("r.1"))
    );
    let hmsg = encode_delivery("a.b", "3", None, b"NATS/1.0 503\r\n\r\n", b"");
    assert_eq!(hmsg, b"HMSG a.b 3 16 16\r\nNATS/1.0 503\r\n\r\n\r\n");
    let ServerFrame::Msg(m) = parse_server(&hmsg).unwrap().unwrap().0 else { panic!("no msg") };
    assert_eq!((m.header_block.len(), m.payload.len()), (16, 0));
    assert_eq!(parse_server(&hmsg[..20]).unwrap(), None);
    assert!(parse_server(b"BOGUS\r\n").is_err());
}

#[test]
fn wildcards_and_call_keys() {
    for (pattern, subject, want) in [
        ("_INBOX.a.*", "_INBOX.a.tok", true),
        ("_INBOX.a.*", "_INBOX.a.tok.more", false),
        ("_INBOX.a.>", "_INBOX.a.tok.more", true),
        ("_INBOX.a.>", "_INBOX.a", false),
        ("_INBOX.a.t", "_INBOX.a.t", true),
        ("_INBOX.a.t", "_INBOX.a.u", false),
    ] {
        assert_eq!(subject_matches(pattern, subject), want, "{pattern} {subject}");
    }
    let key = |request| nats_call("orders", "x", request).key().to_string();
    assert!(key(false).starts_with("nats:pub:"), "{}", key(false));
    assert!(key(true).starts_with("nats:request:"), "{}", key(true));
}

const INFO_PONG: &[u8] = b"INFO {\"server_id\":\"x\"}\r\nPONG\r\n";

#[tokio::test]
async fn record_captures_publishes_and_never_the_credentials() {
    let connect =
        b"CONNECT {\"user\":\"u\",\"pass\":\"s3cret\",\"auth_token\":\"t0ken\"}\r\nPING\r\n";
    let plain = publish_frame("orders.created", None, "", "hello");
    let request = publish_frame("orders.ask", Some("_INBOX.a.t1"), HEADERS, "q");
    let unanswered = publish_frame("orders.lost", Some("_INBOX.a.t2"), "", "z");
    let send = [&connect[..], b"SUB _INBOX.a.* 1\r\n", &plain, &request, &unanswered].concat();
    let msg = encode_delivery("_INBOX.a.t1", "1", None, b"", b"ok");
    let (upstream, server) = scripted(vec![(send.clone(), [INFO_PONG, &msg].concat())]).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect_record(&upstream, &hub).await;
    let want = [INFO_PONG, &msg].concat();
    assert_eq!(exchange(&mut client, &send, &want).await, want);
    drop(client);
    assert_eq!(server.await.unwrap()[0], send, "frames are relayed unchanged");
    assert_eq!(hub.settled_open_calls().await, 0, "each attributed call ends once");

    let effects = hub.effects();
    assert_eq!(effects.len(), 2, "the unanswered request is released, not recorded");
    assert_eq!(effects[0].0, Attribution::Boot);
    assert_eq!(effects[0].1.reply, Reply::Nats { wire: Body::default() });
    assert_eq!(effects[0].1.call, nats_call("orders.created", "hello", false));
    let op: Attribution = Attribution::Op("op1".to_owned().try_into().unwrap());
    assert_eq!(effects[1].0, op);
    assert_eq!(effects[1].1.reply, Reply::Nats { wire: Body::from_bytes(&msg) });
    let Call::Nats { headers, request, .. } = &effects[1].1.call else { panic!("not nats") };
    assert!(*request);
    assert_eq!(headers[0], ("reproit-op".to_owned(), "op1".to_owned()));
    let dump = format!("{effects:?}");
    assert!(!dump.contains("s3cret") && !dump.contains("t0ken"), "credentials were recorded");
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.fail_open, snap.upstream_connects), (2, 0, 1));
}

async fn connect_record(upstream: &str, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    connect(Mode::Record { upstream: upstream.to_owned(), tls: None }, hub).await
}

/// Sends `send`, which the proxy must relay unchanged after it fails open on it, and checks that
/// the later publish is relayed and not recorded.
async fn fails_open(send: Vec<u8>) {
    let after = publish_frame("later", None, "", "x");
    let (upstream, server) =
        scripted(vec![(send.clone(), b"+OK\r\n".to_vec()), (after.clone(), b"+OK\r\n".to_vec())])
            .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect_record(&upstream, &hub).await;
    let step = exchange(&mut client, &send, b"+OK\r\n");
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), step).await.unwrap(), b"+OK\r\n");
    assert_eq!(exchange(&mut client, &after, b"+OK\r\n").await, b"+OK\r\n");
    drop(client);
    let got = server.await.unwrap();
    assert_eq!((&got[0], &got[1]), (&send, &after));
    assert_eq!((stats.snapshot().fail_open, hub.effects().len()), (1, 0));
    assert_eq!(hub.settled_open_calls().await, 0);
}

#[tokio::test]
async fn record_fails_open_on_a_consumer_subscription() {
    fails_open(b"SUB orders.> 1\r\n".to_vec()).await;
}

#[tokio::test]
async fn record_fails_open_on_an_oversized_payload() {
    fails_open(b"PUB big 4194305\r\n".to_vec()).await;
}

#[tokio::test]
async fn record_fails_open_on_a_malformed_line() {
    fails_open(b"WHAT is this\r\n".to_vec()).await;
}

#[tokio::test]
async fn record_fails_open_when_the_server_requires_tls() {
    let info = b"INFO {\"tls_required\":true}\r\n".to_vec();
    let (upstream, server) = scripted(vec![(b"PING\r\n".to_vec(), info.clone())]).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect_record(&upstream, &hub).await;
    assert_eq!(exchange(&mut client, b"PING\r\n", &info).await, info);
    drop(client);
    server.await.unwrap();
    assert_eq!(stats.snapshot().fail_open, 1);
}

#[tokio::test]
async fn a_fail_open_releases_requests_that_wait() {
    let request = publish_frame("orders.ask", Some("_INBOX.a.t1"), HEADERS, "q");
    let bad = b"SUB orders.> 1\r\n".to_vec();
    let send = [request, bad].concat();
    let (upstream, server) = scripted(vec![(send.clone(), b"+OK\r\n".to_vec())]).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, _) = connect_record(&upstream, &hub).await;
    assert_eq!(exchange(&mut client, &send, b"+OK\r\n").await, b"+OK\r\n");
    // Only the fail open ends the tagged call, since the connection is still open.
    assert_eq!(hub.settled_open_calls().await, 0);
    drop(client);
    server.await.unwrap();
    assert_eq!(hub.effects().len(), 0);
    assert_eq!(hub.settled_open_calls().await, 0, "no second release");
}

#[tokio::test]
async fn replay_serves_info_ping_and_verbose_ok() {
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    let info = read_line(&mut client).await;
    assert!(info.starts_with("INFO {") && info.contains("\"headers\":true"), "{info}");
    assert!(info.contains("\"max_payload\":1048576") && info.contains("\"proto\":1"));
    assert_eq!(
        exchange(&mut client, b"CONNECT {\"verbose\":false}\r\nPING\r\n", b"PONG\r\n").await,
        b"PONG\r\n"
    );
    let want = b"+OK\r\n+OK\r\n";
    let send = b"CONNECT {\"verbose\":true}\r\nSUB orders.> 4\r\n";
    assert_eq!(exchange(&mut client, send, want).await, want);
    assert_eq!(stats.snapshot().upstream_connects, 0);
}

#[tokio::test]
async fn replay_readdresses_a_recorded_reply_to_the_new_inbox() {
    let hub = Arc::new(FakeHub::default());
    let recorded = encode_delivery("_INBOX.old.t1", "1", None, b"NATS/1.0\r\nK: v\r\n\r\n", b"ok");
    let call = nats_call("orders.ask", "q", true);
    hub.answer(&call, Replayed::Recorded(Reply::Nats { wire: Body::from_bytes(&recorded) }));
    hub.answer(
        &nats_call("orders.created", "hello", false),
        Replayed::Recorded(Reply::Nats { wire: Body::default() }),
    );
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    read_line(&mut client).await;
    let setup = b"CONNECT {\"verbose\":true}\r\nSUB other.x 3\r\nSUB _INBOX.new.* 9\r\n";
    assert_eq!(
        exchange(&mut client, setup, b"+OK\r\n+OK\r\n+OK\r\n").await,
        b"+OK\r\n+OK\r\n+OK\r\n"
    );
    let plain = publish_frame("orders.created", None, "", "hello");
    assert_eq!(exchange(&mut client, &plain, b"+OK\r\n").await, b"+OK\r\n");
    let ask = publish_frame("orders.ask", Some("_INBOX.new.zz"), "", "q");
    let want = encode_delivery("_INBOX.new.zz", "9", None, b"NATS/1.0\r\nK: v\r\n\r\n", b"ok");
    assert_eq!(exchange(&mut client, &ask, &want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.divergent_replies), (0, 2, 0));
}

#[tokio::test]
async fn replay_answers_and_divergence() {
    let hub = Arc::new(FakeHub::default());
    let ack = |value| Replayed::Answer(Answer::Publish { ack: value });
    hub.answer(&nats_call("ok.plain", "", false), ack(true));
    hub.answer(&nats_call("ok.ask", "", true), ack(true));
    hub.answer(&nats_call("no.plain", "", false), ack(false));
    hub.answer(&nats_call("no.ask", "", true), ack(false));
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    read_line(&mut client).await;
    let sub = b"SUB _INBOX.n.* 2\r\n";
    // A plain publish with no verbose mode gets nothing, so the PING closes the round trip.
    let mut send = sub.to_vec();
    send.extend(publish_frame("ok.plain", None, "", ""));
    send.extend(publish_frame("ok.ask", Some("_INBOX.n.a"), "", ""));
    send.extend(publish_frame("no.plain", None, "", ""));
    send.extend(publish_frame("no.ask", Some("_INBOX.n.b"), "", ""));
    send.extend(publish_frame("none.plain", None, "", ""));
    send.extend(publish_frame("none.ask", Some("_INBOX.n.c"), "", ""));
    let no_resp = |inbox| encode_delivery(inbox, "2", None, b"NATS/1.0 503\r\n\r\n", b"");
    let want = [
        encode_delivery("_INBOX.n.a", "2", None, b"", b"{\"stream\":\"reproit\",\"seq\":1}"),
        b"-ERR 'Permissions Violation for Publish to no.plain'\r\n".to_vec(),
        no_resp("_INBOX.n.b"),
        b"-ERR 'reproit replay diverged'\r\n".to_vec(),
        no_resp("_INBOX.n.c"),
    ]
    .concat();
    assert_eq!(exchange(&mut client, &send, &want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.divergent_replies, snap.upstream_connects), (6, 2, 0));
}

#[tokio::test]
async fn replay_fault_hangs_up_and_malformed_input_closes() {
    let hub = Arc::new(FakeHub::default());
    let fault = Fault::ConnectionRefused;
    hub.answer(
        &nats_call("down", "", false),
        Replayed::Answer(Answer::Fault { protocol: Protocol::Nats, fault }),
    );
    let (mut client, _) = connect(Mode::Replay, &hub).await;
    read_line(&mut client).await;
    let send = publish_frame("down", None, "", "");
    assert_eq!(exchange(&mut client, &send, b"").await, b"");
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "a fault sends nothing");

    let (mut client, _) = connect(Mode::Replay, &hub).await;
    read_line(&mut client).await;
    let want = b"-ERR 'Unknown Protocol Operation'\r\n";
    assert_eq!(exchange(&mut client, b"BOGUS\r\n", want).await, want);
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "the connection closed");
}
