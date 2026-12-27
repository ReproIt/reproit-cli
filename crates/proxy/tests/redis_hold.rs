//! `REPROIT.HOLD <op>`: the tag of a connection that the app leases to one operation at a time.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{FakeHub, encode_command, exchange, scripted, start};
use reproit_proxy::{Attribution, Mode, RedisProxy, Stats};
use tokio::net::TcpStream;

const BAD: &[u8] = b"-ERR reproit REPROIT.HOLD takes one op ID of 1 to 64 [A-Za-z0-9_-] and needs \
    the client name reproit-lease\r\n";
const OK: &[u8] = b"+OK\r\n";

fn cmd(args: &[&str]) -> Vec<u8> {
    encode_command(&args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>())
}

/// Sends each command, and fails when a reply differs. The server answers only the `forwarded`
/// ones, so a tag that the proxy sends on breaks the script.
async fn record(steps: &[(Vec<u8>, &[u8])], forwarded: usize) -> (Arc<FakeHub>, Arc<Stats>) {
    let local = |send: &[u8]| send.windows(8).any(|w| w == b"REPROIT.");
    let script: Vec<_> = steps
        .iter()
        .filter(|(send, _)| !local(send))
        .map(|(send, reply)| (send.clone(), reply.to_vec()))
        .collect();
    assert_eq!(script.len(), forwarded);
    let (upstream, server) = scripted(script).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) =
        start(RedisProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    for (send, want) in steps {
        let got = tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, send, want));
        let got = got.await.expect("a reply");
        assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(want));
    }
    drop(client);
    assert_eq!(server.await.unwrap().last().unwrap().as_slice(), b"", "no tag goes upstream");
    (hub, stats)
}

fn ops(hub: &FakeHub) -> Vec<Attribution> {
    hub.effects().into_iter().filter(|(.., support)| !support).map(|(at, ..)| at).collect()
}

fn op(id: &str) -> Attribution {
    Attribution::Op(id.to_owned().try_into().unwrap())
}

#[tokio::test]
async fn a_held_tag_covers_each_command_until_the_next_one() {
    let get = || cmd(&["GET", "k"]);
    let value: &[u8] = b"$1\r\n1\r\n";
    let steps = [
        (cmd(&["CLIENT", "SETNAME", "reproit-lease"]), OK),
        (cmd(&["REPROIT.HOLD", "op-a"]), OK),
        (get(), value),
        // A keepalive is no call of the op, and it does not use up the tag.
        (cmd(&["PING"]), b"+PONG\r\n"),
        (get(), value),
        // `REPROIT.OP` stays a tag for one command.
        (cmd(&["REPROIT.OP", "op-x"]), OK),
        (get(), value),
        (get(), value),
        (cmd(&["REPROIT.HOLD", "op-b"]), OK),
        (get(), value),
    ];
    let (hub, stats) = record(&steps, 7).await;
    assert_eq!(ops(&hub), [op("op-a"), op("op-a"), op("op-x"), op("op-a"), op("op-b")]);
    assert_eq!((hub.lost.load(Ordering::SeqCst), stats.snapshot().fail_open), (0, 0));
}

/// The next command waits for the reply to the tag, so nothing after it can carry it along.
#[tokio::test]
async fn the_reply_to_a_tag_does_not_wait_for_another_command() {
    let (get, value) = (cmd(&["GET", "k"]), b"$1\r\n1\r\n".to_vec());
    let (upstream, server) = scripted(vec![(get.clone(), value.clone())]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(RedisProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let tag = cmd(&["REPROIT.OP", "op-a"]);
    for (send, want) in [(tag.clone(), OK.to_vec()), ([get, tag].concat(), [&value, OK].concat())] {
        let got = tokio::time::timeout(Duration::from_secs(5), exchange(&mut client, &send, &want));
        assert_eq!(got.await.expect("a reply"), want);
    }
    drop(client);
    server.await.unwrap();
}

/// A reconnect loses the held tag. The call can then be from an op that has ended, so it goes
/// to no op, also when only one is in flight.
#[tokio::test]
async fn a_leased_connection_without_a_tag_records_nothing_and_fails_closed() {
    let steps = [
        (cmd(&["CLIENT", "SETNAME", "reproit-lease"]), OK),
        (cmd(&["PING"]), b"+PONG\r\n"),
        (cmd(&["GET", "k"]), b"$1\r\n1\r\n"),
        (cmd(&["REPROIT.HOLD", "bad id"]), BAD),
        (cmd(&["GET", "k"]), b"$1\r\n1\r\n"),
        (cmd(&["QUIT"]), OK),
    ];
    let (hub, _) = record(&steps, 5).await;
    assert_eq!(ops(&hub), []);
    assert_eq!(hub.lost.load(Ordering::SeqCst), 2, "one for each GET, none for PING and QUIT");
}

/// Without the name, a reconnect would make the calls look like those of any other client.
#[tokio::test]
async fn a_held_tag_needs_the_client_name_of_a_lease() {
    let steps = [
        (cmd(&["CLIENT", "SETNAME", "web"]), OK),
        (cmd(&["REPROIT.HOLD", "op-a"]), BAD),
        (cmd(&["GET", "k"]), b"$1\r\n1\r\n"),
    ];
    let (hub, _) = record(&steps, 2).await;
    assert_eq!((ops(&hub), hub.lost.load(Ordering::SeqCst)), (vec![Attribution::Boot], 0));
}

#[tokio::test]
async fn replay_answers_a_held_tag_itself() {
    let hub = Arc::new(FakeHub::default());
    let (addr, stats) = start(RedisProxy { mode: Mode::Replay }, &hub).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let send = [cmd(&["CLIENT", "SETNAME", "reproit-lease"]), cmd(&["REPROIT.HOLD", "a"])].concat();
    let want = [OK, OK].concat();
    assert_eq!(exchange(&mut client, &send, &want).await, want);
    assert_eq!(stats.snapshot().divergent_replies, 0);
}
