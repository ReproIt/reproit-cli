//! Redis proxy over real sockets: record pipelined commands, replay them, answer and diverge,
//! and fail open on a frame that is not RESP.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, encode_command, exchange, scripted, start};
use reproit_proxy::{Attribution, Mode, RedisProxy, Replayed, Stats};
use reproit_record::{Answer, Body, Call, RedisValue, Reply};
use tokio::net::TcpStream;

fn cmd(args: &[&str]) -> Vec<u8> {
    let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
    encode_command(&args)
}

/// A Redis proxy in `mode` for `hub`, and a client connected to it.
async fn connect(mode: Mode, hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(RedisProxy { mode }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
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
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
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
    let (mut client, stats) = connect(Mode::Replay, &replay_hub).await;
    let cases: Vec<(Vec<u8>, &[u8])> = vec![
        (gets, &get_replies),
        (set, b"+OK\r\n"),
        (cmd(&["INCR", "n"]), b":5\r\n"),
        (cmd(&["DEL", "k"]), b"-ERR reproit replay diverged\r\n"),
        (cmd(&["SELECT", "2"]), b"+OK\r\n"),
        (cmd(&["HELLO", "4"]), b"-NOPROTO unsupported protocol version\r\n"),
        // The ioredis ready check has no recording here, and it must not give `diverged`.
        (cmd(&["INFO"]), b"$0\r\n\r\n"),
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
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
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

/// An empty line where a RESP type byte belongs must not panic the connection task. Record
/// must fail open on it from either side, and replay must answer with an error.
#[tokio::test]
async fn an_empty_resp_line_fails_open_in_record_and_errors_in_replay() {
    let empty_arg = b"*1\r\n\r\n".to_vec();
    // From the client, then from the server, each on its own connection.
    let cases = [
        (empty_arg.clone(), b"-ERR Protocol error\r\n".to_vec()),
        (cmd(&["GET", "k"]), b"\r\n".to_vec()),
    ];
    for (send, reply) in cases {
        let (upstream, server) = scripted(vec![(send.clone(), reply.clone())]).await;
        let hub = Arc::new(FakeHub::default());
        let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
        let got =
            tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, &send, &reply));
        assert_eq!(got.await.expect("the bytes were relayed"), reply);
        drop(client);
        assert_eq!(server.await.unwrap()[0], send);
        assert_eq!((stats.snapshot().fail_open, hub.effects().len()), (1, 0));
    }

    let (mut client, _) = connect(Mode::Replay, &Arc::new(FakeHub::default())).await;
    let want = b"-ERR reproit malformed frame: empty resp line\r\n";
    let got = tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, &empty_arg, want));
    assert_eq!(got.await.expect("replay answers"), want);
}

#[tokio::test]
async fn op_tag_attributes_the_next_command_and_stays_local() {
    let tag = |op: &str| cmd(&["REPROIT.OP", op]);
    let (get_a, get_b, set) = (cmd(&["GET", "a"]), cmd(&["GET", "b"]), cmd(&["SET", "k", "v"]));
    let (reply_a, reply_b) = (b"$1\r\n1\r\n".to_vec(), b"$1\r\n2\r\n".to_vec());
    let (upstream, server) = scripted(vec![
        (get_a.clone(), reply_a.clone()),
        ([get_b.clone(), set.clone()].concat(), [reply_b.clone(), b"+OK\r\n".to_vec()].concat()),
    ])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    // The client reads the tag reply before the command reply, as the SDK wrappers do.
    assert_eq!(exchange(&mut client, &[tag("op-1"), get_a].concat(), b"+OK\r\n").await, b"+OK\r\n");
    assert_eq!(exchange(&mut client, &[], &reply_a).await, reply_a);
    // Pipelined: a bad tag, then a good tag for GET b, then an untagged SET.
    let bad = [cmd(&["REPROIT.OP"]), tag("bad id"), tag(&"x".repeat(65))].concat();
    let send = [bad, tag("op_2"), get_b, set].concat();
    let err = b"-ERR reproit REPROIT.OP takes one op ID of 1 to 64 [A-Za-z0-9_-]\r\n".repeat(3);
    let want = [err, b"+OK\r\n".to_vec(), reply_b, b"+OK\r\n".to_vec()].concat();
    assert_eq!(exchange(&mut client, &send, &want).await, want);
    drop(client);
    let got = server.await.unwrap();
    assert_eq!(got.last().unwrap().as_slice(), b"", "no tag goes upstream");
    let ops: Vec<Attribution> = hub.effects().into_iter().map(|(a, _, _)| a).collect();
    let op = |id: &str| Attribution::Op(id.to_owned().try_into().unwrap());
    assert_eq!(ops, [op("op-1"), op("op_2"), Attribution::Boot]);
    assert_eq!((stats.snapshot().calls, stats.snapshot().fail_open), (3, 0));
}

#[tokio::test]
async fn op_tag_reply_keeps_its_place_when_the_connection_fails_open() {
    let (get, subscribe) = (cmd(&["GET", "a"]), cmd(&["SUBSCRIBE", "ch"]));
    let subscribed = b"*3\r\n$9\r\nsubscribe\r\n$2\r\nch\r\n:1\r\n".to_vec();
    let (upstream, server) = scripted(vec![(
        [get.clone(), subscribe.clone()].concat(),
        [b"$-1\r\n".to_vec(), subscribed.clone()].concat(),
    )])
    .await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    let send = [get, cmd(&["REPROIT.OP", "op-1"]), subscribe].concat();
    let want = [b"$-1\r\n".to_vec(), b"+OK\r\n".to_vec(), subscribed].concat();
    // A lost tag reply leaves the client waiting for bytes that never come.
    let got = tokio::time::timeout(Duration::from_secs(10), exchange(&mut client, &send, &want));
    assert_eq!(got.await.expect("the tag reply was lost"), want);
    drop(client);
    assert_eq!(server.await.unwrap().last().unwrap().as_slice(), b"", "no tag goes upstream");
    assert_eq!((stats.snapshot().fail_open, hub.effects().len()), (1, 1));
}

#[tokio::test]
async fn replay_answers_op_tags_locally() {
    let hub = Arc::new(FakeHub::default());
    let (mut client, stats) = connect(Mode::Replay, &hub).await;
    let send = [cmd(&["REPROIT.OP", "op-1"]), cmd(&["REPROIT.OP", "a", "b"])].concat();
    let want = b"+OK\r\n-ERR reproit REPROIT.OP takes one op ID of 1 to 64 [A-Za-z0-9_-]\r\n";
    assert_eq!(exchange(&mut client, &send, want).await, want);
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.divergent_replies), (0, 0));
}

/// A capture never holds the password of `AUTH`, `HELLO`, and other commands.
#[tokio::test]
async fn passwords_are_masked_and_replay_accepts_any() {
    let commands = |secret: &str| {
        let rule = format!(">{secret}");
        [
            cmd(&["auth", secret]),
            cmd(&["AUTH", "app", secret]),
            format!("AUTH {secret}\r\n").into_bytes(),
            cmd(&["HELLO", "3", "auth", "app", secret, "SETNAME", "web"]),
            cmd(&["CONFIG", "SET", "maxmemory", "1", "requirepass", secret]),
            cmd(&["config", "set", "MasterAuth", secret]),
            cmd(&["ACL", "SETUSER", "app", "on", &rule]),
            cmd(&["MIGRATE", "host", "1", "k", "0", "5", "AUTH", secret]),
            cmd(&["MIGRATE", "host", "1", "k", "0", "5", "AUTH2", "app", secret]),
        ]
    };
    let mut steps: Vec<_> =
        commands("fake-pw-1").into_iter().map(|c| (c, b"+OK\r\n".to_vec())).collect();
    let unknown = b"-ERR unknown command 'HELLO', with args beginning with: 'fake-pw-1' \r\n";
    steps.push((cmd(&["HELLO", "2", "AUTH", "app", "fake-pw-1"]), unknown.to_vec()));
    let (upstream, _server) = scripted(steps.clone()).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, _) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    for (send, reply) in &steps {
        assert_eq!(&exchange(&mut client, send, reply).await, reply);
    }
    let effects = hub.effects();
    assert_eq!(effects.len(), steps.len());
    let stored = format!("{effects:?}");
    assert!(!stored.contains("fake-pw"), "{stored}");
    assert!(stored.contains("maxmemory") && stored.contains("app"), "{stored}");

    let replay = FakeHub::replaying(&hub);
    let (mut client, stats) = connect(Mode::Replay, &replay).await;
    for send in commands("other") {
        assert_eq!(exchange(&mut client, &send, b"+OK\r\n").await, b"+OK\r\n");
    }
    let send = cmd(&["HELLO", "2", "AUTH", "app", "other"]);
    let want = b"-ERR unknown command 'HELLO'\r\n";
    assert_eq!(exchange(&mut client, &send, want).await, want);
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// A capture never holds the passwords in the reply to `CONFIG GET`.
#[tokio::test]
async fn passwords_in_a_config_get_reply_are_masked() {
    let map = |head: &str, password: &str| {
        let size = password.len();
        format!(
            "{head}\r\n$9\r\nmaxmemory\r\n$1\r\n0\r\n$11\r\nrequirepass\r\n${size}\r\n{password}\r\n\
             $10\r\nmasterauth\r\n${size}\r\n{password}\r\n"
        )
        .into_bytes()
    };
    let hash = b"*2\r\n$4\r\npass\r\n$2\r\nok\r\n".to_vec();
    let steps = vec![
        (cmd(&["config", "get", "*"]), map("*6", "fake-pw-1")),
        (cmd(&["CONFIG", "GET", "requirepass", "masterauth"]), map("%3", "fake-pw-1")),
        (cmd(&["CONFIG", "GET", "nothing"]), b"*0\r\n".to_vec()),
        (cmd(&["HGETALL", "k"]), hash.clone()),
    ];
    let (upstream, _server) = scripted(steps.clone()).await;
    let hub = Arc::new(FakeHub::default());
    let (mut client, _) = connect(Mode::Record { upstream, tls: None }, &hub).await;
    for (send, reply) in &steps {
        assert_eq!(&exchange(&mut client, send, reply).await, reply, "the app gets the real reply");
    }
    let replies: Vec<Reply> = hub.effects().into_iter().map(|e| e.1.reply).collect();
    let want = [map("*6", "***"), map("%3", "***"), b"*0\r\n".to_vec(), hash];
    assert_eq!(replies, want.map(|wire| Reply::Redis { wire: Body::from_bytes(&wire) }));
}
