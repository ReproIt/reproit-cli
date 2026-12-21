//! The NATS proxy with a real server and the real `async-nats` client: record a publish with a
//! header and a `JetStream` publish, then replay both with no upstream socket.

#![cfg(not(windows))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{self, stream};
use common::{Container, FakeHub, docker_available, start};
use reproit_proxy::{Attribution, Mode, NatsProxy, Stats};
use reproit_record::{Body, Call, Reply};
use tokio::net::TcpStream;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

/// Waits until the server accepts connections, then makes the stream. This client talks to the
/// server directly, not through the proxy.
async fn prepare(addr: &str) {
    let url = format!("nats://{addr}");
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok()
            && let Ok(client) = async_nats::connect(&url).await
        {
            let config = stream::Config {
                name: "ORDERS".into(),
                subjects: vec!["orders.>".into()],
                ..Default::default()
            };
            if jetstream::new(client).create_stream(config).await.is_ok() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("the NATS server did not start");
}

/// The calls of the test: a plain publish with an op tag, then a `JetStream` publish.
async fn app(proxy: std::net::SocketAddr) -> jetstream::publish::PublishAck {
    let client = timeout(WAIT, async_nats::connect(format!("nats://{proxy}"))).await;
    let client = client.expect("connect in time").expect("connect");
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("reproit-op", "op1");
    let publish = client.publish_with_headers("plain.event", headers, "hello".into());
    timeout(WAIT, publish).await.unwrap().unwrap();
    timeout(WAIT, client.flush()).await.unwrap().unwrap();
    let js = jetstream::new(client);
    let ack = js.publish("orders.created", "payload".into());
    let ack = timeout(WAIT, async { ack.await?.await }).await;
    ack.expect("the ack arrives").expect("a publish ack")
}

async fn proxy(mode: Mode, hub: &Arc<FakeHub>) -> (std::net::SocketAddr, Arc<Stats>) {
    start(NatsProxy { mode }, hub).await
}

#[tokio::test]
async fn record_then_replay_publishes() {
    if !docker_available("nats_live") {
        return;
    }
    let container = Container::run(4222, &["nats:2", "-js"]);
    prepare(&container.addr).await;

    let hub = Arc::new(FakeHub::default());
    let (addr, stats) =
        proxy(Mode::Record { upstream: container.addr.clone(), tls: None }, &hub).await;
    let recorded_ack = app(addr).await;
    assert_eq!(recorded_ack.stream, "ORDERS");
    for _ in 0..100 {
        if hub.effects().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let effects = hub.effects();
    assert_eq!(effects.len(), 2, "{effects:?}");
    assert_eq!(hub.settled_open_calls().await, 0);
    let op = Attribution::Op("op1".to_owned().try_into().unwrap());
    let (attribution, plain, _) = &effects[0];
    assert_eq!(attribution, &op);
    let Call::Nats { subject, request: plain_request, .. } = &plain.call else { panic!("no") };
    assert_eq!((subject.as_str(), *plain_request), ("plain.event", false));
    assert_eq!(plain.reply, Reply::Nats { wire: Body::default() });
    let (_, request, _) = &effects[1];
    let Call::Nats { subject, request: is_request, .. } = &request.call else { panic!("no") };
    assert_eq!((subject.as_str(), *is_request), ("orders.created", true));
    let Reply::Nats { wire } = &request.reply else { panic!("not a NATS reply") };
    assert!(wire.as_text().is_some_and(|text| text.contains("\"stream\":\"ORDERS\"")), "{wire:?}");
    let snap = stats.snapshot();
    assert_eq!((snap.calls, snap.fail_open, snap.upstream_connects), (2, 0, 1));

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = proxy(Mode::Replay, &replay_hub).await;
    let replayed_ack = app(addr).await;
    assert_eq!(
        (replayed_ack.stream, replayed_ack.sequence),
        (recorded_ack.stream, recorded_ack.sequence)
    );
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 0, 2));
}
