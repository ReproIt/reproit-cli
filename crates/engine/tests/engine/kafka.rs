//! One Kafka batch with the records of concurrent requests, through the real proxy, recorder, and
//! replayer. Each capture holds its own records only, and replays in another grouping.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Control, RecordStats, Recorder, Replayer, Store};
use reproit_proxy::kafka_codec::with_size;
use reproit_proxy::kafka_produce::{
    PartitionResult, encode_produce_response, parse_produce_response,
};
use reproit_proxy::{Hub, KafkaProxy, Mode, Stats, serve};
use reproit_record::{Call, Capture, Ticks, TraceLink};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::{local_store, op, outcome, recorder_over, request};
use crate::incomplete::start;
use crate::kafka_wire::{batch, produce, produce_to, tagged};

const TOPIC: &str = "orders";

async fn read_reply(app: &mut TcpStream) -> Vec<u8> {
    let read = async {
        let mut body = vec![0; app.read_u32().await.unwrap() as usize];
        app.read_exact(&mut body).await.unwrap();
        body
    };
    tokio::time::timeout(Duration::from_secs(5), read).await.expect("a reply")
}

/// A broker that answers one request with `reply`, or closes without one.
async fn broker(reply: Option<Vec<u8>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let size = tcp.read_u32().await.unwrap() as usize;
        tcp.read_exact(&mut vec![0; size]).await.unwrap();
        if let Some(reply) = reply {
            tcp.write_all(&reply).await.unwrap();
            let _ = tcp.read_u8().await;
        }
    });
    addr
}

/// The reply of a broker for `partitions` of the topic.
fn answer(partitions: &[(i32, PartitionResult)]) -> Vec<u8> {
    let layout = vec![(TOPIC.to_owned(), partitions.iter().map(|p| p.0).collect())];
    let results: Vec<PartitionResult> = partitions.iter().map(|p| p.1).collect();
    encode_produce_response(1, 8, &layout, &results, (0, 0))
}

/// One record process: the ops in `ops` are open while the app sends `send`, and all then fail.
struct Recorded {
    stats: RecordStats,
    captures: BTreeMap<String, Capture>,
}

async fn record(ops: &[&str], sends: &[(Vec<u8>, Option<Vec<u8>>)]) -> Recorded {
    let store: Arc<Store> = local_store("kafka");
    let recorder: Arc<Recorder> = recorder_over(&store);
    for id in ops {
        recorder.start(op(id), request(), TraceLink::default());
    }
    for (send, reply) in sends {
        let upstream = broker(reply.clone()).await.to_string();
        let mode = Mode::Record { upstream, tls: None };
        let proxy = start(KafkaProxy { mode }, &recorder).await;
        let mut app = TcpStream::connect(proxy).await.unwrap();
        app.write_all(send).await.unwrap();
        if reply.is_some() {
            read_reply(&mut app).await;
        }
        // The proxy gives the calls to the recorder after it forwards the reply.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for id in ops {
        recorder.end(op(id), outcome(500), Ticks::default());
    }
    recorder.flush().await;
    let mut captures = BTreeMap::new();
    for id in store.list().await.unwrap() {
        let capture = store.load(&id).await.unwrap();
        captures.insert(capture.op_id.to_string(), capture);
    }
    Recorded { stats: recorder.stats(), captures }
}

/// The keys of the records of each recorded call.
fn keys(capture: &Capture) -> Vec<Vec<String>> {
    let of = |call: &Call| {
        let Call::Kafka { records } = call else { panic!("not a kafka call") };
        let key =
            |r: &reproit_record::KafkaRecord| r.key.as_ref().unwrap().as_text().unwrap().to_owned();
        records.iter().map(key).collect()
    };
    capture.effects.iter().map(|effect| of(&effect.call)).collect()
}

struct Replay {
    replayer: Arc<Replayer>,
    app: TcpStream,
}

impl Replay {
    async fn of(capture: &Capture) -> Self {
        let replayer = Replayer::new(capture.clone(), BTreeMap::new());
        replayer.start(capture.op_id.clone(), request(), TraceLink::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hub: Arc<dyn Hub> = replayer.clone();
        let proxy = Arc::new(KafkaProxy { mode: Mode::Replay });
        tokio::spawn(serve(listener, proxy, hub, Arc::new(Stats::default())));
        Self { replayer, app: TcpStream::connect(addr).await.unwrap() }
    }

    /// Publishes the records `keys` in one request to partition 0, as with the synthetic
    /// metadata, and returns the result of that partition.
    async fn publish(&mut self, keys: &[&str]) -> PartitionResult {
        let records: Vec<_> = keys.iter().map(|key| tagged(key, &["x"])).collect();
        self.app.write_all(&produce(8, 7, 1, TOPIC, 0, &batch(&records))).await.unwrap();
        parse_produce_response(&read_reply(&mut self.app).await, 8).unwrap()[0]
    }
}

/// Partition 0 holds `a1 b1 a2` and partition 1 holds `b2`, which the broker refuses.
fn mixed_batch() -> (Vec<u8>, Vec<u8>) {
    let zero = batch(&[tagged("a1", &["a"]), tagged("b1", &["b"]), tagged("a2", &["a"])]);
    let one = batch(&[tagged("b2", &["b"])]);
    let send = produce_to(8, 1, -1, TOPIC, &[(0, zero), (1, one)]);
    (send, answer(&[(0, (0, 10)), (1, (10, -1))]))
}

#[tokio::test]
async fn each_op_gets_its_own_records_and_results() {
    let (send, response) = mixed_batch();
    let got = record(&["a", "b"], &[(send, Some(response))]).await;
    let stats = &got.stats;
    assert_eq!((stats.captures, stats.dropped_incomplete, stats.dropped_ambiguous), (2, 0, 0));
    assert_eq!(keys(&got.captures["a"]), [["a1", "a2"]]);
    assert_eq!(keys(&got.captures["b"]), [["b1", "b2"]]);

    // Together, as recorded: the offsets are those of the records of this op.
    let mut replay = Replay::of(&got.captures["a"]).await;
    assert_eq!(replay.publish(&["a1", "a2"]).await, (0, 10));
    assert!(replay.replayer.divergence().is_none());
    // One by one.
    let mut replay = Replay::of(&got.captures["a"]).await;
    assert_eq!(replay.publish(&["a1"]).await, (0, 10));
    let left = replay.replayer.unused_effects();
    let Call::Kafka { records } = &left[0].call else { panic!("not a kafka call") };
    assert_eq!((left.len(), records.len(), replay.replayer.calls_served()), (1, 1, 1));
    // One base offset describes the two records of a split call, so the gap of `b1` is not kept.
    assert_eq!(replay.publish(&["a2"]).await, (0, 11));
    assert_eq!(replay.replayer.unused_effects().len(), 0);
    assert!(replay.replayer.divergence().is_none());

    // The error of one recorded partition reaches the app, which has one partition in replay.
    let mut replay = Replay::of(&got.captures["b"]).await;
    assert_eq!(replay.publish(&["b1", "b2"]).await.0, 10);
    let mut replay = Replay::of(&got.captures["b"]).await;
    assert_eq!(replay.publish(&["b1"]).await, (0, 11));
    assert_eq!(replay.publish(&["b2"]).await.0, 10);
    // A record of the other op, or one record twice, is not in this capture.
    for keys in [["a1"], ["b1"]] {
        assert_eq!(replay.publish(&keys).await.0, 2, "{keys:?}");
    }
    assert!(replay.replayer.divergence().is_some());
}

#[tokio::test]
async fn calls_that_were_apart_replay_as_one_request() {
    let send = |key: &str| {
        let send = produce(8, 1, -1, TOPIC, 0, &batch(&[tagged(key, &["a"])]));
        (send, Some(answer(&[(0, (0, 5))])))
    };
    let got = record(&["a"], &[send("a1"), send("a2")]).await;
    assert_eq!(keys(&got.captures["a"]), [["a1"], ["a2"]]);
    let mut replay = Replay::of(&got.captures["a"]).await;
    assert_eq!(replay.publish(&["a2", "a1"]).await, (0, 5));
    assert_eq!(replay.replayer.unused_effects().len(), 0);
    assert!(replay.replayer.divergence().is_none());
}

#[tokio::test]
async fn untagged_records_follow_the_attribution_rules() {
    let records = batch(&[tagged("a1", &["a"]), tagged("u", &[])]);
    let send = produce(8, 1, -1, TOPIC, 0, &records);
    let one = [(send.clone(), Some(answer(&[(0, (0, 5))])))];
    // With one op open, an untagged record is that op's.
    let got = record(&["a"], &one).await;
    assert_eq!(keys(&got.captures["a"]), [["a1", "u"]]);
    assert_eq!((got.stats.captures, got.stats.dropped_incomplete), (1, 0));
    // With two, it makes both ambiguous, so no capture holds it.
    let got = record(&["a", "b"], &one).await;
    assert_eq!((got.stats.captures, got.stats.dropped_ambiguous), (0, 2));
}

#[tokio::test]
async fn a_record_of_two_ops_is_lost_to_both() {
    let records = batch(&[tagged("a1", &["a"]), tagged("ab", &["a", "b"]), tagged("c1", &["c"])]);
    let send = produce(8, 1, -1, TOPIC, 0, &records);
    let got = record(&["a", "b", "c"], &[(send, Some(answer(&[(0, (0, 5))])))]).await;
    assert_eq!((got.stats.captures, got.stats.dropped_incomplete), (1, 2));
    assert_eq!(keys(&got.captures["c"]), [["c1"]]);
}

#[tokio::test]
async fn a_split_call_waits_for_its_reply_or_counts_as_missing() {
    let (send, _) = mixed_batch();
    let got = record(&["a", "b"], &[(send, None)]).await;
    assert_eq!((got.stats.captures, got.stats.dropped_incomplete), (0, 2));
}

#[tokio::test]
async fn a_split_batch_with_acks_zero_needs_no_reply() {
    let records = batch(&[tagged("a1", &["a"]), tagged("b1", &["b"])]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let store = local_store("kafka-acks");
    let recorder = recorder_over(&store);
    for id in ["a", "b"] {
        recorder.start(op(id), request(), TraceLink::default());
    }
    let proxy = start(KafkaProxy { mode: Mode::Record { upstream, tls: None } }, &recorder).await;
    let mut app = TcpStream::connect(proxy).await.unwrap();
    app.write_all(&produce(7, 1, 0, TOPIC, 0, &records)).await.unwrap();
    let _server = listener.accept().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    for id in ["a", "b"] {
        recorder.end(op(id), outcome(500), Ticks::default());
    }
    recorder.flush().await;
    assert_eq!(recorder.stats().captures, 2);
    for id in store.list().await.unwrap() {
        let capture = store.load(&id).await.unwrap();
        let mut replay = Replay::of(&capture).await;
        let key = format!("{}1", capture.op_id);
        replay
            .app
            .write_all(&produce(7, 1, 0, TOPIC, 0, &batch(&[tagged(&key, &[])])))
            .await
            .unwrap();
        // `acks=0` gets no reply, so the next reply is for the next request.
        replay.app.write_all(&with_size(&crate::kafka_wire::header(22, 0, 9))).await.unwrap();
        assert_eq!(read_reply(&mut replay.app).await[..4], 9i32.to_be_bytes());
        assert_eq!(replay.replayer.unused_effects().len(), 0, "{key}");
    }
}
