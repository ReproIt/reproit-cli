//! Redis proxy over real sockets: record pipelined commands, replay them, answer and diverge,
//! and fail open on a frame that is not RESP.

mod common;

use std::sync::Arc;

use common::{FakeHub, exchange, scripted, start};
use reproit_proxy::{Attribution, Mode, RedisProxy, Replayed, encode_command};
use reproit_record::{Answer, Body, Call, RedisValue, Reply};
use tokio::net::TcpStream;

fn cmd(args: &[&str]) -> Vec<u8> {
    let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
    encode_command(&args)
}

#[tokio::test]
async fn record_then_replay_pipelined_commands() {
    let ping = cmd(&["PING"]);
    let set = cmd(&["SET", "k", "v"]);
    let gets = [cmd(&["GET", "k"]), b"GET missing\r\n".to_vec()].concat();
    let get_replies = b"$1\r\nv\r\n$-1\r\n".to_vec();
    let (upstream, server) = scripted(vec![
        (ping.clone(), b"+PONG\r\n".to_vec()),
        (set.clone(), b"+OK\r\n".to_vec()),
        (gets.clone(), get_replies.clone()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) =
        start(RedisProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &ping, b"+PONG\r\n").await, b"+PONG\r\n");
    assert_eq!(exchange(&mut client, &set, b"+OK\r\n").await, b"+OK\r\n");
    assert_eq!(exchange(&mut client, &gets, &get_replies).await, get_replies);
    drop(client);
    server.await.unwrap();

    let effects = hub.effects();
    let summary: Vec<(Vec<Body>, Body, bool)> = effects
        .iter()
        .map(|(attribution, effect, support)| {
            let expected = if *support { Attribution::Dropped } else { Attribution::Boot };
            assert_eq!(attribution, &expected);
            let (Call::Redis { args }, Reply::Redis { wire }) = (&effect.call, &effect.reply)
            else {
                panic!("not redis")
            };
            (args.clone(), wire.clone(), *support)
        })
        .collect();
    let text = |s: &str| Body::Text(s.into());
    let want = vec![
        (vec![text("PING")], text("+PONG\r\n"), true),
        (vec![text("SET"), text("k"), text("v")], text("+OK\r\n"), false),
        (vec![text("GET"), text("k")], text("$1\r\nv\r\n"), false),
        (vec![text("GET"), text("missing")], text("$-1\r\n"), false),
    ];
    assert_eq!(summary, want);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.calls, snap.fail_open), (1, 4, 0));

    let replay_hub = FakeHub::replaying(&hub);
    let answer = Call::Redis { args: vec![text("INCR"), text("n")] };
    replay_hub.answer(&answer, Replayed::Answer(Answer::Redis(RedisValue::Int(5))));
    let (addr, stats) = start(RedisProxy { mode: Mode::Replay }, &replay_hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let cases: Vec<(Vec<u8>, &[u8])> = vec![
        (gets, &get_replies),
        (set, b"+OK\r\n"),
        (cmd(&["INCR", "n"]), b":5\r\n"),
        (cmd(&["DEL", "k"]), b"-ERR reproit replay diverged\r\n"),
        (cmd(&["SELECT", "2"]), b"+OK\r\n"),
        (cmd(&["HELLO", "3"]), b"-NOPROTO unsupported\r\n"),
    ];
    for (send, want) in cases {
        assert_eq!(exchange(&mut client, &send, want).await, want);
    }
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 1));
}

#[tokio::test]
async fn record_fails_open_on_garbage() {
    let get = cmd(&["GET", "k"]);
    let garbage = b"*x\r\nmore bytes\r\n".to_vec();
    let (upstream, server) = scripted(vec![
        (get.clone(), b"$1\r\nv\r\n".to_vec()),
        (garbage.clone(), b"-ERR Protocol error\r\n".to_vec()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) =
        start(RedisProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut client, &get, b"$1\r\nv\r\n").await, b"$1\r\nv\r\n");
    let want = b"-ERR Protocol error\r\n";
    assert_eq!(exchange(&mut client, &garbage, want).await, want, "bytes still relayed");
    drop(client);
    let got = server.await.unwrap();
    assert_eq!(got[1], garbage);
    let snap = stats.snapshot();
    assert_eq!((snap.fail_open, snap.calls), (1, 1));
    assert_eq!(hub.effects().len(), 1, "nothing recorded after failing open");
}
