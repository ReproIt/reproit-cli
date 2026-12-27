//! The calls that StackExchange.Redis makes on its own: the handshake with `ECHO <random>`, and
//! the second connection that subscribes to its control channel. The bytes are those that
//! version 2.13.26 sends to a Redis 7 server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, encode_command, exchange, scripted, start};
use reproit_proxy::{Attribution, Mode, RedisProxy, Stats};
use tokio::net::TcpStream;

const CONTROL: &str = "__Booksleeve_MasterChanged";
const DIVERGED: &[u8] = b"-ERR reproit replay diverged\r\n";

fn cmd(args: &[&str]) -> Vec<u8> {
    encode_command(&args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>())
}

/// A frame of bulk strings and one integer: `kind` is `*` in RESP2 and `>` in RESP3.
fn event(kind: char, name: &str, channel: &str, count: usize) -> Vec<u8> {
    let (n, c) = (name.len(), channel.len());
    format!("{kind}3\r\n${n}\r\n{name}\r\n${c}\r\n{channel}\r\n:{count}\r\n").into_bytes()
}

fn message(kind: char, channel: &str) -> Vec<u8> {
    let c = channel.len();
    format!("{kind}3\r\n$7\r\nmessage\r\n${c}\r\n{channel}\r\n$1\r\n*\r\n").into_bytes()
}

async fn connect(mode: Mode, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(RedisProxy { mode }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
}

/// Sends `send` and fails when the reply is not `want`, also when it never comes.
async fn check(client: &mut TcpStream, send: &[u8], want: &[u8]) {
    let got = tokio::time::timeout(Duration::from_secs(5), exchange(client, send, want));
    let got = got.await.expect("a reply of the wanted length");
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(want));
}

/// Records `steps` on one connection. Returns the hub, and how often recording stopped.
async fn record(steps: &[(Vec<u8>, Vec<u8>)]) -> (Arc<FakeHub>, u64) {
    let (upstream, server) = scripted(steps.to_vec()).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    for (send, reply) in steps {
        check(&mut client, send, reply).await;
    }
    drop(client);
    server.await.unwrap();
    (hub, stats.snapshot().fail_open)
}

#[tokio::test]
async fn echo_gives_back_the_bytes_that_the_client_sends() {
    let echo = |id: &[u8]| encode_command(&[b"ECHO", id]);
    let reply = |id: &[u8]| [b"$16\r\n", id, b"\r\n"].concat();
    let (recorded, live) = (b"\x93\xf9*\xc4H\xdc\xe9\r\n\xc6\x16\x17\xf8\x14\xe2\x06", [0xff; 16]);
    let (hub, _) = record(&[(echo(recorded), reply(recorded))]).await;
    // The bytes can be of a request, and replay does not need them.
    assert_eq!(hub.effects(), []);

    let (mut client, stats) = connect(Mode::Replay, &FakeHub::replaying(&hub)).await;
    check(&mut client, &echo(&live), &reply(&live)).await;
    assert_eq!(stats.snapshot().divergent_replies, 0);
    // In a transaction the server queues it, so only the recording has the reply.
    check(&mut client, &cmd(&["MULTI"]), DIVERGED).await;
    check(&mut client, &echo(&live), DIVERGED).await;
}

#[tokio::test]
async fn the_control_subscription_is_relayed_and_never_recorded() {
    let pong = b"*2\r\n$4\r\npong\r\n$0\r\n\r\n".to_vec();
    let guid = "0f8fad5b-d9cb-469f-a165-70867728950e";
    for (kind, ping) in [('*', pong), ('>', b"+PONG\r\n".to_vec())] {
        let steps = vec![
            (cmd(&["GET", "a"]), b"$1\r\n1\r\n".to_vec()),
            // A message that comes with the next reply answers no command.
            (
                cmd(&["SUBSCRIBE", CONTROL]),
                [event(kind, "subscribe", CONTROL, 1), message(kind, CONTROL)].concat(),
            ),
            (cmd(&["PING"]), [message(kind, CONTROL), ping].concat()),
            (cmd(&["UNSUBSCRIBE", guid]), event(kind, "unsubscribe", guid, 1)),
            (cmd(&["UNSUBSCRIBE"]), event(kind, "unsubscribe", CONTROL, 0)),
            (cmd(&["GET", "b"]), b"$1\r\n2\r\n".to_vec()),
        ];
        let (hub, fail_open) = record(&steps).await;
        assert_eq!((fail_open, hub.lost.load(std::sync::atomic::Ordering::SeqCst)), (0, 0));
        let calls: Vec<String> =
            hub.effects().iter().map(|(_, effect, _)| format!("{:?}", effect.reply)).collect();
        assert_eq!(calls.len(), 2, "only the GETs: {calls:?}");
        assert!(calls[0].contains("1\\r\\n1\\r\\n") && calls[1].contains("1\\r\\n2\\r\\n"));
    }
}

#[tokio::test]
async fn replay_answers_the_control_subscription_offline() {
    let hello = b"%1\r\n$5\r\nproto\r\n:3\r\n".to_vec();
    let (hub, _) = record(&[(cmd(&["HELLO", "3"]), hello.clone())]).await;
    let resp2_pong: &[u8] = b"*2\r\n$4\r\npong\r\n$0\r\n\r\n";
    for (kind, ping, null) in [('*', resp2_pong, "$-1"), ('>', b"+PONG\r\n", "_")] {
        let (mut client, stats) = connect(Mode::Replay, &FakeHub::replaying(&hub)).await;
        if kind == '>' {
            check(&mut client, &cmd(&["HELLO", "3"]), &hello).await;
        }
        let none = format!("{kind}3\r\n$11\r\nunsubscribe\r\n{null}\r\n:0\r\n").into_bytes();
        check(&mut client, &cmd(&["PING"]), b"+PONG\r\n").await;
        let subscribed = event(kind, "subscribe", CONTROL, 1);
        check(&mut client, &cmd(&["SUBSCRIBE", CONTROL]), &subscribed).await;
        check(&mut client, &cmd(&["PING"]), ping).await;
        let other = event(kind, "unsubscribe", "0f8f", 1);
        check(&mut client, &cmd(&["UNSUBSCRIBE", "0f8f"]), &other).await;
        let ended = event(kind, "unsubscribe", CONTROL, 0);
        check(&mut client, &cmd(&["UNSUBSCRIBE", CONTROL]), &ended).await;
        check(&mut client, &cmd(&["UNSUBSCRIBE"]), &none).await;
        check(&mut client, &cmd(&["PING"]), b"+PONG\r\n").await;
        assert_eq!(stats.snapshot().divergent_replies, 0);
    }
}

/// Replay has no messages for a channel of the app, so it must not act as if it had.
#[tokio::test]
async fn a_subscription_of_the_app_stays_a_limit() {
    for args in [&["SUBSCRIBE", "news"][..], &["SUBSCRIBE", CONTROL, "news"], &["PSUBSCRIBE", "*"]]
    {
        let reply = event('*', "subscribe", args[1], 1);
        let (_, fail_open) = record(&[(cmd(args), reply)]).await;
        assert_eq!(fail_open, 1, "{args:?}");
        let (mut client, stats) = connect(Mode::Replay, &Arc::new(FakeHub::default())).await;
        check(&mut client, &cmd(args), DIVERGED).await;
        assert_eq!(stats.snapshot().divergent_replies, 1, "{args:?}");
    }
}

/// A connection can come at any time, so its handshake is no call of the request in flight.
#[tokio::test]
async fn the_handshake_is_support_and_has_an_answer_without_a_recording() {
    let empty: &[u8] = b"*0\r\n";
    let unknown: &[u8] = b"-ERR unknown command\r\n";
    let calls: [(&[&str], &[u8]); 7] = [
        (&["CONFIG", "GET", "timeout"], empty),
        (&["CONFIG", "GET", "slave-read-only"], empty),
        (&["CONFIG", "GET", "replica-read-only"], empty),
        (&["CONFIG", "GET", "databases"], empty),
        (&["SENTINEL", "MASTERS"], unknown),
        (&["CLUSTER", "NODES"], unknown),
        (&["GET", "__Booksleeve_TieBreak"], b"$-1\r\n"),
    ];
    let found = b"*2\r\n$1\r\na\r\n$1\r\nb\r\n".to_vec();
    let steps: Vec<_> = calls.iter().map(|(args, _)| (cmd(args), found.clone())).collect();
    let (hub, _) = record(&steps).await;
    for (attribution, effect, support) in hub.effects() {
        assert!(support && attribution == Attribution::Dropped, "{:?}", effect.call);
    }
    let (mut client, stats) = connect(Mode::Replay, &FakeHub::replaying(&hub)).await;
    for (send, reply) in &steps {
        check(&mut client, send, reply).await;
    }
    let (mut client, _) = connect(Mode::Replay, &Arc::new(FakeHub::default())).await;
    for (args, want) in calls {
        check(&mut client, &cmd(args), want).await;
    }
    assert_eq!(stats.snapshot().divergent_replies, 0);

    // In a transaction the reply is `QUEUED`, which no other connection may get.
    let queued = (cmd(&["CONFIG", "GET", "databases"]), b"+QUEUED\r\n".to_vec());
    let (hub, _) = record(&[(cmd(&["MULTI"]), b"+OK\r\n".to_vec()), queued]).await;
    assert!(hub.effects().iter().all(|(_, _, support)| !support));
    // The same commands with other arguments are calls of the app.
    for args in [&["CONFIG", "GET", "maxmemory"][..], &["CLUSTER", "INFO"], &["GET", "k"]] {
        let (hub, _) = record(&[(cmd(args), found.clone())]).await;
        assert!(!hub.effects()[0].2, "{args:?}");
        check(&mut client, &cmd(args), DIVERGED).await;
    }
}
