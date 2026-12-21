//! The AMQP proxy against a real `RabbitMQ` with the `lapin` client: record a confirmed publish,
//! then replay it with no broker.

#![cfg(not(windows))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Container, FakeHub, docker_available, start};
use lapin::options::{BasicPublishOptions, ConfirmSelectOptions, QueueDeclareOptions};
use lapin::types::{AMQPValue, FieldTable};
use lapin::{BasicProperties, Connection, ConnectionProperties};
use reproit_proxy::{AmqpProxy, Attribution, Mode};
use reproit_record::{Call, Reply};

const QUEUE: &str = "reproit-live";

/// `RabbitMQ` takes several seconds to start. Wait until it completes an AMQP handshake.
async fn wait_for_broker(addr: &str) {
    let uri = format!("amqp://guest:guest@{addr}/%2f");
    for _ in 0..120 {
        if let Ok(conn) = Connection::connect(&uri, ConnectionProperties::default()).await {
            let _ = conn.close(200, "ready".into()).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    panic!("RabbitMQ did not accept AMQP connections");
}

/// Declares a queue, turns on confirms, publishes one tagged message, and returns whether the
/// broker (or replay) confirmed it with an ack.
async fn publish_confirmed(addr: std::net::SocketAddr) -> bool {
    let uri = format!("amqp://guest:guest@{addr}/%2f");
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.unwrap();
    let channel = conn.create_channel().await.unwrap();
    // RabbitMQ 4 refuses transient queues.
    let options = QueueDeclareOptions::durable();
    channel.queue_declare(QUEUE.into(), options, FieldTable::default()).await.unwrap();
    channel.confirm_select(ConfirmSelectOptions::default()).await.unwrap();
    let mut headers = FieldTable::default();
    headers.insert("reproit-op".into(), AMQPValue::LongString("op1".into()));
    let props = BasicProperties::default().with_headers(headers);
    let confirm = channel
        .basic_publish(
            "".into(),
            QUEUE.into(),
            BasicPublishOptions::default(),
            b"live payload",
            props,
        )
        .await
        .unwrap();
    let confirmation = tokio::time::timeout(Duration::from_secs(10), confirm)
        .await
        .expect("a confirm arrives")
        .unwrap();
    let _ = conn.close(200, "done".into()).await;
    confirmation.is_ack()
}

#[tokio::test]
async fn confirmed_publish_records_through_rabbitmq_and_replays_without_it() {
    if !docker_available("amqp_live") {
        return;
    }
    let broker = Container::run(5672, &["rabbitmq:4"]);
    wait_for_broker(&broker.addr).await;

    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: broker.addr.clone(), tls: None };
    let (addr, stats) = start(AmqpProxy { mode }, &hub).await;
    assert!(publish_confirmed(addr).await, "the broker acked through the proxy");
    assert_eq!(hub.settled_open_calls().await, 0);
    let effects = hub.effects();
    assert_eq!(effects.len(), 1, "only the publish is recorded");
    let (attribution, effect, support) = &effects[0];
    assert_eq!(
        (attribution, support),
        (&Attribution::Op("op1".to_owned().try_into().unwrap()), &false)
    );
    let Call::Amqp { exchange, routing_key, body, .. } = &effect.call else { panic!("not amqp") };
    assert_eq!((exchange.as_str(), routing_key.as_str()), ("", QUEUE));
    assert_eq!(body.to_bytes().unwrap(), b"live payload");
    let Reply::Amqp { wire } = &effect.reply else { panic!("not amqp") };
    assert!(!wire.is_empty(), "the confirm frame is recorded");
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.fail_open, snap.calls), (1, 0, 1));

    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(AmqpProxy { mode: Mode::Replay }, &replay_hub).await;
    assert!(publish_confirmed(addr).await, "replay acks the recorded publish");
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies, snap.calls), (0, 0, 1));
}
