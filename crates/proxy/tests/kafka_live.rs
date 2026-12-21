//! Kafka proxy against Redpanda: a real client produces through the record proxy, which shows
//! the client only the proxy, and then through a replay proxy with no upstream.

#![cfg(not(windows))]

mod common;

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, docker, docker_available, start};
use reproit_proxy::{Attribution, KafkaProxy, Mode};
use reproit_record::{Call, Reply};
use rskafka::chrono::{TimeZone, Utc};
use rskafka::client::ClientBuilder;
use rskafka::client::partition::{Compression, UnknownTopicHandling};
use rskafka::record::Record;

const TOPIC: &str = "orders";

/// A Redpanda container on a fixed host port. It stops, and so is removed, on drop.
struct Redpanda {
    id: String,
    addr: String,
}

impl Redpanda {
    fn run() -> Self {
        // The broker advertises its host port, so the port must be known before it starts.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let publish = format!("127.0.0.1:{port}:9092");
        let advertise = format!("127.0.0.1:{port}");
        let id = docker(&[
            "run",
            "-d",
            "--rm",
            "-p",
            &publish,
            "redpandadata/redpanda:latest",
            "redpanda",
            "start",
            "--mode",
            "dev-container",
            "--smp",
            "1",
            "--kafka-addr",
            "0.0.0.0:9092",
            "--advertise-kafka-addr",
            &advertise,
        ]);
        Self { id, addr: advertise }
    }

    /// Waits until the broker answers, and creates the topic.
    async fn ready(&self) {
        for _ in 0..120 {
            if let Ok(client) = ClientBuilder::new(vec![self.addr.clone()]).build().await {
                let controller = client.controller_client().unwrap();
                if controller.create_topic(TOPIC, 1, 1, 5_000).await.is_ok() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("redpanda did not become ready");
    }
}

impl Drop for Redpanda {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["stop", "-t", "1", &self.id]).output();
    }
}

async fn produce_one(bootstrap: String) {
    let client = ClientBuilder::new(vec![bootstrap]).build().await.unwrap();
    let partition = client.partition_client(TOPIC, 0, UnknownTopicHandling::Retry).await.unwrap();
    let record = Record {
        key: Some(b"k1".to_vec()),
        value: Some(b"hello".to_vec()),
        headers: BTreeMap::from([("reproit-op".to_owned(), b"op1".to_vec())]),
        timestamp: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
    };
    partition.produce(vec![record], Compression::NoCompression).await.unwrap();
}

#[tokio::test]
async fn record_then_replay_a_produce() {
    if !docker_available("kafka_live") {
        return;
    }
    let broker = Redpanda::run();
    broker.ready().await;

    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: broker.addr.clone(), tls: None };
    let (proxy, stats) = start(KafkaProxy { mode }, &hub).await;
    tokio::time::timeout(Duration::from_secs(60), produce_one(proxy.to_string()))
        .await
        .expect("produce through the record proxy");
    // A client that went around the proxy would leave no recording.
    let effects = hub.effects();
    assert_eq!(effects.len(), 1, "the produce went through the proxy");
    let (attribution, effect, _) = &effects[0];
    assert_eq!(attribution, &Attribution::Op("op1".to_owned().try_into().unwrap()));
    let (Call::Kafka { records }, Reply::Kafka { version, wire }) = (&effect.call, &effect.reply)
    else {
        panic!("not a kafka effect")
    };
    assert_eq!((records.len(), records[0].topic.as_str()), (1, TOPIC));
    assert!((3..=8).contains(version) && !wire.is_empty());
    let snap = stats.snapshot();
    assert!(snap.upstream_connects >= 1 && snap.calls == 1 && snap.fail_open == 0, "{snap:?}");

    let replay_hub = FakeHub::replaying(&hub);
    let (proxy, stats) = start(KafkaProxy { mode: Mode::Replay }, &replay_hub).await;
    tokio::time::timeout(Duration::from_secs(60), produce_one(proxy.to_string()))
        .await
        .expect("produce through the replay proxy");
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 0, 1));
}
