//! The queue stand-in of replay, with the bytes that Celery and `BullMQ` send. No server runs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reproit_proxy::{Attribution, Hub, QueueProxy, Replayed};
use reproit_record::{Answer, Call, Effect, OpId, Protocol};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

mod common;
use common::{encode_command, start};

/// What the stand-in told the engine: `publish`, or the command of a read.
#[derive(Default)]
struct Heard(Mutex<Vec<String>>);

impl Hub for Heard {
    fn attribute(&self, _: Protocol, _: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }
    fn record(&self, _: Attribution, _: Effect, _: bool) {}
    fn replay(&self, _: &Call) -> Option<Replayed> {
        self.0.lock().unwrap().push("publish".to_owned());
        Some(Replayed::Answer(Answer::Publish { ack: true }))
    }
    fn queue_read(&self, command: &str) {
        self.0.lock().unwrap().push(command.to_owned());
    }
}

/// The replies to `commands` on one connection, and what the engine heard.
async fn talk(commands: &[&[&[u8]]]) -> (String, Vec<String>) {
    let hub = Arc::new(Heard::default());
    let (addr, _stats) = start(QueueProxy::new(sha1), &hub).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let bytes: Vec<u8> = commands.iter().flat_map(|args| encode_command(args)).collect();
    stream.write_all(&bytes).await.unwrap();
    stream.write_all(&encode_command(&[b"QUIT"])).await.unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    let out = String::from_utf8(out).unwrap();
    let heard = hub.0.lock().unwrap().clone();
    (out.strip_suffix("+OK\r\n").unwrap().to_owned(), heard)
}

#[tokio::test]
async fn celery_declares_a_queue_and_adds_a_task() {
    let (out, heard) = talk(&[
        &[b"SELECT", b"1"],
        &[b"MULTI"],
        &[b"LLEN", b"mail"],
        &[b"LLEN", b"mail\x06\x163"],
        &[b"LLEN", b"mail\x06\x166"],
        &[b"LLEN", b"mail\x06\x169"],
        &[b"EXEC"],
        &[b"SADD", b"_kombu.binding.mail", b"mail\x06\x16\x06\x16mail"],
        &[b"SMEMBERS", b"_kombu.binding.mail"],
        &[b"LPUSH", b"mail", b"{}"],
        &[b"SUBSCRIBE", b"celery-task-meta-1"],
        &[b"UNSUBSCRIBE", b"celery-task-meta-1"],
    ])
    .await;
    let queued = "+QUEUED\r\n".repeat(4);
    let bound = "$12\r\nmail\x06\x16\x06\x16mail\r\n";
    let channel = "$18\r\ncelery-task-meta-1\r\n";
    let want = format!(
        "+OK\r\n+OK\r\n{queued}*4\r\n:0\r\n:0\r\n:0\r\n:0\r\n:1\r\n*1\r\n{bound}:1\r\n\
         *3\r\n$9\r\nsubscribe\r\n{channel}:1\r\n*3\r\n$11\r\nunsubscribe\r\n{channel}:0\r\n"
    );
    assert_eq!(out, want);
    assert_eq!(heard, ["publish"]);
}

/// `EVAL` first and `EVALSHA` after it, as ioredis does. The reply is the ID of the job.
#[tokio::test]
async fn bullmq_adds_jobs_by_script() {
    let add: &[u8] = b"--[[\n  Adds a delayed job to the queue by doing the following:\n]]";
    let idle: &[u8] = b"--[[\n  Move next job to be processed to active, lock it\n]]";
    let release: &[u8] = b"--[[\n  Moves a parent out of the waiting-children state if\n]]";
    let sha = sha1(add);
    let auto: &[u8] = b"\x93\xa7bull:m:\xa0\xa4send";
    let custom: &[u8] = b"\x93\xa7bull:m:\xa4id-7\xa4send";
    let (out, heard) = talk(&[
        &[b"evalsha", sha.as_bytes(), b"1", b"bull:m:wait", auto],
        &[b"eval", add, b"1", b"bull:m:wait", auto],
        &[b"evalsha", sha.as_bytes(), b"1", b"bull:m:wait", custom],
        &[b"eval", idle, b"1", b"bull:m:wait", b"x"],
        &[b"multi"],
        &[b"eval", release, b"1", b"bull:m:1", b"1"],
        &[b"exec"],
        &[b"hset", b"bull:m:meta", b"opts.maxLenEvents", b"10000"],
    ])
    .await;
    let want = "-NOSCRIPT No matching script. Please use EVAL.\r\n$1\r\n1\r\n$4\r\nid-7\r\n\
                *4\r\n:0\r\n:0\r\n:0\r\n:0\r\n+OK\r\n+QUEUED\r\n*1\r\n:0\r\n:1\r\n";
    assert_eq!(out, want);
    assert_eq!(heard, ["publish", "publish"]);
}

/// Any name that differs for each script. The engine gives the real one.
fn sha1(text: &[u8]) -> String {
    format!("{:040x}", text.len())
}

/// A made-up reply to a read could turn a failure into a false `fixed`.
#[tokio::test]
async fn a_read_is_refused_and_heard() {
    let reads: [&[&[u8]]; 6] = [
        &[b"GET", b"celery-task-meta-1"],
        &[b"LLEN", b"mail"],
        &[b"SMEMBERS", b"members"],
        &[b"SET", b"lock", b"1", b"NX"],
        &[b"HSET", b"user:1", b"a", b"b"],
        &[b"EVAL", b"return 1", b"0"],
    ];
    let (out, heard) = talk(&reads).await;
    assert_eq!(out.matches("-ERR reproit: no reply to ").count(), reads.len(), "{out}");
    assert_eq!(heard, ["GET", "LLEN", "SMEMBERS", "SET", "HSET", "EVAL"]);
}

/// A consumer waits with no reply. An idle `BullMQ` worker is no read of the app.
#[tokio::test]
async fn a_blocking_read_waits_until_the_client_leaves() {
    let reads: [(&[&[u8]], &[&str]); 2] =
        [(&[b"bzpopmin", b"bull:m:marker", b"5"], &[]), (&[b"BRPOP", b"mail", b"1"], &["BRPOP"])];
    for (command, want) in reads {
        let hub = Arc::new(Heard::default());
        let (addr, _stats) = start(QueueProxy::new(sha1), &hub).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(&encode_command(command)).await.unwrap();
        let read = tokio::time::timeout(Duration::from_millis(300), stream.read_u8()).await;
        assert!(read.is_err(), "{read:?}");
        assert_eq!(*hub.0.lock().unwrap(), want);
    }
}
