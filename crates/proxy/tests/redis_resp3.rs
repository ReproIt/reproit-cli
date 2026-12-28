//! Replay of `HELLO` and `AUTH` with any credentials, and of replies that the recording got in
//! the other protocol.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, encode_command, exchange, start};
use reproit_proxy::{Mode, RedisProxy, Replayed, Stats};
use reproit_record::{Answer, Body, Call, RedisValue, Reply};
use tokio::net::TcpStream;

fn cmd(line: &str) -> Vec<u8> {
    let args: Vec<&[u8]> = line.split(' ').map(str::as_bytes).collect();
    encode_command(&args)
}

fn call(line: &str) -> Call {
    Call::Redis { args: line.split(' ').map(|arg| Body::Text(arg.into())).collect() }
}

fn recorded(hub: &FakeHub, line: &str, wire: &str) {
    let wire = Body::from_bytes(wire.as_bytes());
    hub.answer(&call(line), Replayed::Recorded(Reply::Redis { wire }));
}

async fn replay(hub: &Arc<FakeHub>) -> (TcpStream, Arc<Stats>) {
    let (addr, stats) = start(RedisProxy { mode: Mode::Replay }, hub).await;
    (TcpStream::connect(addr).await.unwrap(), stats)
}

async fn check(client: &mut TcpStream, line: &str, want: &str) {
    let send = cmd(line);
    let got = exchange(client, &send, want.as_bytes());
    let got = tokio::time::timeout(Duration::from_secs(5), got).await.expect(line);
    assert_eq!(String::from_utf8_lossy(&got), want, "{line}");
}

/// The reply to a `HELLO` that the capture does not have.
fn server_info(resp3: bool) -> String {
    let (head, proto) = if resp3 { ("%7", 3) } else { ("*14", 2) };
    format!(
        "{head}\r\n$6\r\nserver\r\n$5\r\nredis\r\n$7\r\nversion\r\n$5\r\n7.4.0\r\n\
         $5\r\nproto\r\n:{proto}\r\n$2\r\nid\r\n:1\r\n$4\r\nmode\r\n$10\r\nstandalone\r\n\
         $4\r\nrole\r\n$6\r\nmaster\r\n$7\r\nmodules\r\n*0\r\n"
    )
}

#[tokio::test]
async fn hello_and_auth_take_any_credentials() {
    // The recording had a password, and this replay has none or another one.
    let hub = Arc::new(FakeHub::default());
    recorded(&hub, "HELLO 3 AUTH *** ***", "%1\r\n$5\r\nproto\r\n:3\r\n");
    let (mut client, stats) = replay(&hub).await;
    let (two, three) = (server_info(false), server_info(true));
    check(&mut client, "HELLO", &two).await;
    check(&mut client, "HELLO 3", &three).await;
    check(&mut client, "HELLO", &three).await;
    check(&mut client, "HELLO 3 AUTH u p SETNAME n", &three).await;
    check(&mut client, "HELLO 3 SETNAME n AUTH u p", &three).await;
    check(&mut client, "HELLO 3 AUTH default other", "%1\r\n$5\r\nproto\r\n:3\r\n").await;
    check(&mut client, "HELLO 2", &two).await;
    check(&mut client, "AUTH p", "+OK\r\n").await;
    check(&mut client, "AUTH u p", "+OK\r\n").await;
    check(&mut client, "CLIENT SETINFO LIB-NAME node-redis", "+OK\r\n").await;
    check(&mut client, "CLIENT SETNAME n", "+OK\r\n").await;
    check(&mut client, "CLIENT ID", ":1\r\n").await;
    let maint = "CLIENT MAINT_NOTIFICATIONS ON moving-endpoint-type internal-ip";
    check(&mut client, maint, "+OK\r\n").await;
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

#[tokio::test]
async fn hello_refuses_what_redis_refuses() {
    let (mut client, stats) = replay(&Arc::new(FakeHub::default())).await;
    let noproto = "-NOPROTO unsupported protocol version\r\n";
    check(&mut client, "HELLO 3", &server_info(true)).await;
    check(&mut client, "HELLO 1", noproto).await;
    check(&mut client, "HELLO 4", noproto).await;
    let integer = "-ERR Protocol version is not an integer or out of range\r\n";
    check(&mut client, "HELLO x", integer).await;
    check(&mut client, "HELLO 2 AUTH u", "-ERR Syntax error in HELLO\r\n").await;
    check(&mut client, "HELLO 2 NOPE", "-ERR Syntax error in HELLO\r\n").await;
    check(&mut client, "AUTH", "-ERR wrong number of arguments for 'auth' command\r\n").await;
    // No refusal changed the protocol.
    check(&mut client, "HELLO", &server_info(true)).await;
    assert_eq!(stats.snapshot().divergent_replies, 0);
}

/// A command, the reply in RESP2, and the reply in RESP3.
const BOTH: &[(&str, &str, &str)] = &[
    ("GET none", "$-1\r\n", "_\r\n"),
    ("BLPOP q 1", "*-1\r\n", "_\r\n"),
    ("GET k", "$1\r\nv\r\n", "$1\r\nv\r\n"),
    ("HGETALL h", "*2\r\n$1\r\nf\r\n$1\r\nv\r\n", "%1\r\n$1\r\nf\r\n$1\r\nv\r\n"),
    ("CONFIG GET dir", "*2\r\n$3\r\ndir\r\n$1\r\n/\r\n", "%1\r\n$3\r\ndir\r\n$1\r\n/\r\n"),
    ("SMEMBERS s", "*1\r\n$1\r\nm\r\n", "~1\r\n$1\r\nm\r\n"),
    ("ZSCORE z m", "$3\r\n1.5\r\n", ",1.5\r\n"),
    ("ZMSCORE z m n", "*2\r\n$1\r\n2\r\n$-1\r\n", "*2\r\n,2\r\n_\r\n"),
    ("ZRANK z m WITHSCORE", "*2\r\n:0\r\n$1\r\n2\r\n", "*2\r\n:0\r\n,2\r\n"),
    ("ZPOPMIN z", "*2\r\n$1\r\nm\r\n$1\r\n2\r\n", "*2\r\n$1\r\nm\r\n,2\r\n"),
    ("ZPOPMAX z 1", "*2\r\n$1\r\nm\r\n$1\r\n2\r\n", "*1\r\n*2\r\n$1\r\nm\r\n,2\r\n"),
    ("ZRANGE z 0 -1 WITHSCORES", "*2\r\n$1\r\nm\r\n$1\r\n2\r\n", "*1\r\n*2\r\n$1\r\nm\r\n,2\r\n"),
    ("ZRANGE z 0 -1", "*2\r\n$1\r\nm\r\n$1\r\nn\r\n", "*2\r\n$1\r\nm\r\n$1\r\nn\r\n"),
    (
        "HRANDFIELD h 1 WITHVALUES",
        "*2\r\n$1\r\nf\r\n$1\r\nv\r\n",
        "*1\r\n*2\r\n$1\r\nf\r\n$1\r\nv\r\n",
    ),
    (
        "XREAD STREAMS s 0",
        "*1\r\n*2\r\n$1\r\ns\r\n*1\r\n*2\r\n$3\r\n1-0\r\n*2\r\n$1\r\nf\r\n$1\r\nv\r\n",
        "%1\r\n$1\r\ns\r\n*1\r\n*2\r\n$3\r\n1-0\r\n*2\r\n$1\r\nf\r\n$1\r\nv\r\n",
    ),
];

#[tokio::test]
async fn a_recorded_reply_takes_the_protocol_of_the_replay_connection() {
    // Recorded in one protocol, replayed in the same one and in the other one.
    for recorded_resp3 in [false, true] {
        let hub = Arc::new(FakeHub::default());
        for (line, resp2, resp3) in BOTH {
            recorded(&hub, line, if recorded_resp3 { resp3 } else { resp2 });
        }
        for resp3 in [false, true] {
            let (mut client, stats) = replay(&hub).await;
            if resp3 {
                check(&mut client, "HELLO 3", &server_info(true)).await;
            }
            for (line, two, three) in BOTH {
                check(&mut client, line, if resp3 { three } else { two }).await;
            }
            assert_eq!(stats.snapshot().divergent_replies, 0);
        }
    }
}

#[tokio::test]
async fn resp3_types_reach_no_resp2_client() {
    let hub = Arc::new(FakeHub::default());
    let types = "|1\r\n+ttl\r\n:1\r\n*5\r\n#t\r\n#f\r\n(12\r\n=6\r\ntxt:hi\r\n!5\r\nERR x\r\n";
    recorded(&hub, "EVAL s 0", types);
    let deep = format!("{}:1\r\n", "*1\r\n".repeat(65));
    recorded(&hub, "EVAL deep 0", &deep);
    let (mut client, stats) = replay(&hub).await;
    check(&mut client, "EVAL s 0", "*5\r\n:1\r\n:0\r\n$2\r\n12\r\n$2\r\nhi\r\n-ERR x\r\n").await;
    assert_eq!(stats.snapshot().divergent_replies, 0);
    // Beyond the nesting limit, replay says so and does not send bytes that the client refuses.
    check(&mut client, "EVAL deep 0", "-ERR reproit replay diverged\r\n").await;
    assert_eq!(stats.snapshot().divergent_replies, 1);
}

/// An `--answer` has no map or double type, so the command gives it one.
#[tokio::test]
async fn an_answer_takes_the_shape_of_the_command() {
    let hub = Arc::new(FakeHub::default());
    let field = |text: &str| RedisValue::Bulk(text.into());
    let hash = RedisValue::Array(vec![field("f"), field("v")]);
    hub.answer(&call("HGETALL h"), Replayed::Answer(Answer::Redis(hash)));
    let (mut client, _) = replay(&hub).await;
    check(&mut client, "HELLO 3", &server_info(true)).await;
    check(&mut client, "HGETALL h", "%1\r\n$1\r\nf\r\n$1\r\nv\r\n").await;
}
