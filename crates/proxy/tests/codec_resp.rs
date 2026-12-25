//! RESP2 and RESP3 framing: reply frames with the full grammar, partial frames, commands in
//! array and inline form, and answer encoding.

mod common;

use std::sync::Arc;

use common::{FakeHub, encode_command, exchange, scripted, start};
use reproit_proxy::{Mode, RedisProxy, ReplyFrame, encode_value, parse_command, reply_frame};
use reproit_record::RedisValue;
use tokio::net::TcpStream;

#[derive(Debug, PartialEq)]
enum Want {
    Frame(ReplyFrame, usize),
    Partial,
    Error,
}

#[test]
fn reply_frames() {
    use ReplyFrame::{Push, Reply};
    use Want::{Error, Frame, Partial};
    const CASES: &[(&[u8], Want)] = &[
        (b"+OK\r\n", Frame(Reply, 5)),
        (b"-ERR no\r\n", Frame(Reply, 9)),
        (b":42\r\n", Frame(Reply, 5)),
        (b"$3\r\nfoo\r\n", Frame(Reply, 9)),
        (b"$3\r\nfoo\r\n+next\r\n", Frame(Reply, 9)),
        (b"$-1\r\n", Frame(Reply, 5)),
        (b"*-1\r\n", Frame(Reply, 5)),
        (b"*2\r\n$1\r\na\r\n*1\r\n:1\r\n", Frame(Reply, 19)),
        (b"_\r\n", Frame(Reply, 3)),
        (b",1.5\r\n", Frame(Reply, 6)),
        (b"#t\r\n", Frame(Reply, 4)),
        (b"(12345678901234567890\r\n", Frame(Reply, 23)),
        (b"!3\r\nerr\r\n", Frame(Reply, 9)),
        (b"=7\r\ntxt:abc\r\n", Frame(Reply, 13)),
        (b"%1\r\n+k\r\n:1\r\n", Frame(Reply, 12)),
        (b"~2\r\n:1\r\n:2\r\n", Frame(Reply, 12)),
        (b">2\r\n+message\r\n+hi\r\n", Frame(Push, 19)),
        (b"|1\r\n+ttl\r\n:3\r\n+OK\r\n", Frame(Reply, 19)),
        (b"$3\r\nfo", Partial),
        (b"$3\r\nfoo", Partial),
        (b"*2\r\n:1\r\n", Partial),
        (b"%1\r\n+k\r\n", Partial),
        (b"|1\r\n+ttl\r\n:3\r\n", Partial),
        (b"+OK", Partial),
        (b"", Partial),
        (b"$3\r\nfooXY", Error),
        (b"$?\r\n;3\r\nfoo\r\n;0\r\n", Error),
        (b"@1\r\n", Error),
        (b"$999999999\r\n", Error),
        // An empty line where a type byte belongs is an error, not a panic.
        (b"\r\n", Error),
        (b"*1\r\n\r\n", Error),
    ];
    for (bytes, want) in CASES {
        let got = match reply_frame(bytes) {
            Ok(Some((kind, used))) => Want::Frame(kind, used),
            Ok(None) => Want::Partial,
            Err(_) => Want::Error,
        };
        assert_eq!(&got, want, "{}", String::from_utf8_lossy(bytes));
    }
}

#[test]
fn commands() {
    type Case = (&'static [u8], Option<(&'static [&'static [u8]], usize)>);
    const CASES: &[Case] = &[
        (b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n", Some((&[b"GET", b"k"], 20))),
        (b"*1\r\n$4\r\nPING\r\n*1\r\n", Some((&[b"PING"], 14))),
        (b"*1\r\n$0\r\n\r\n", Some((&[b""], 10))),
        (b"*0\r\n", Some((&[], 4))),
        (b"PING\r\n", Some((&[b"PING"], 6))),
        (b"SET  k   v\n", Some((&[b"SET", b"k", b"v"], 11))),
        (b"\r\n", Some((&[], 2))),
        (b"*2\r\n$3\r\nGET\r\n", None),
        (b"*2\r\n$3\r\nGET\r\n$1\r\n", None),
        (b"*2\r\n$3\r\nGE", None),
        (b"PING", None),
    ];
    for (bytes, want) in CASES {
        let got = parse_command(bytes).unwrap();
        let want = want.map(|(args, used)| (args.iter().map(|a| a.to_vec()).collect(), used));
        assert_eq!(got, want, "{}", String::from_utf8_lossy(bytes));
    }
    // `*1` then an empty line must be an error, not a panic.
    for bad in [&b"*1\r\n:1\r\n"[..], b"*x\r\n", b"*1\r\n$-5\r\n", b"*1\r\n\r\n"] {
        assert!(parse_command(bad).is_err(), "{}", String::from_utf8_lossy(bad));
    }
    let encoded = encode_command(&[b"SET", b"k", b"v"]);
    assert_eq!(encoded, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n");
    assert_eq!(parse_command(&encoded).unwrap().unwrap().1, encoded.len());
}

#[test]
fn answer_values() {
    let cases: Vec<(RedisValue, bool, &[u8])> = vec![
        (RedisValue::Simple("OK".into()), false, b"+OK\r\n"),
        (RedisValue::Error("ERR x\ny".into()), false, b"-ERR x y\r\n"),
        (RedisValue::Int(-3), false, b":-3\r\n"),
        (RedisValue::Bulk(b"hi".to_vec()), false, b"$2\r\nhi\r\n"),
        (RedisValue::Null, false, b"$-1\r\n"),
        (RedisValue::Null, true, b"_\r\n"),
        (
            RedisValue::Array(vec![RedisValue::Int(1), RedisValue::Null]),
            false,
            b"*2\r\n:1\r\n$-1\r\n",
        ),
    ];
    for (value, resp3, want) in cases {
        let encoded = encode_value(&value, resp3);
        assert_eq!(encoded, want, "{value:?}");
        assert_eq!(reply_frame(&encoded).unwrap().unwrap().1, encoded.len());
    }
}

/// Every later capture holds the setup of a connection, so a command with a value of a request
/// must not be setup.
#[tokio::test]
async fn setup_holds_no_value_of_a_request() {
    let commands: [(&[&[u8]], Option<bool>); 7] = [
        (&[b"CLIENT", b"ID"], Some(true)),
        (&[b"CLIENT", b"MAINT_NOTIFICATIONS", b"ON"], Some(true)),
        (&[b"PING"], Some(true)),
        (&[b"CLIENT", b"SETNAME", b"ann"], None),
        (&[b"CLIENT", b"GETNAME"], Some(false)),
        (&[b"CLIENT", b"LIST"], Some(false)),
        (&[b"PING", b"ann"], Some(false)),
    ];
    let steps = commands.map(|(args, _)| (encode_command(args), b"+OK\r\n".to_vec()));
    let (upstream, _server) = scripted(steps.to_vec()).await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream, tls: None };
    let (addr, _) = start(RedisProxy { mode }, &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    for (args, _) in commands {
        assert_eq!(exchange(&mut app, &encode_command(args), b"+OK\r\n").await, b"+OK\r\n");
    }
    let support: Vec<_> = hub.effects().into_iter().map(|(.., support)| support).collect();
    let want: Vec<_> = commands.iter().filter_map(|(_, support)| *support).collect();
    assert_eq!(support, want);
}
