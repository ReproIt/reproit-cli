//! Broker publishes: NATS, AMQP, and Kafka call keys, writes, answers, and the JSON shape.

use reproit_record::{Answer, Body, Call, KafkaRecord, Protocol, RecordError};
use serde_json::json;

fn nats(subject: &str, payload: &str, request: bool, trace: &str) -> Call {
    Call::Nats {
        subject: subject.to_owned(),
        headers: vec![("traceparent".to_owned(), trace.to_owned())],
        payload: Body::Text(payload.to_owned()),
        request,
    }
}

fn amqp(exchange: &str, routing_key: &str, body: &str, trace: &str) -> Call {
    Call::Amqp {
        exchange: exchange.to_owned(),
        routing_key: routing_key.to_owned(),
        headers: vec![("reproit-op".to_owned(), trace.to_owned())],
        body: Body::Text(body.to_owned()),
    }
}

fn kafka(topic: &str, partition: i32, value: &str, trace: &str) -> Call {
    let record = KafkaRecord {
        topic: topic.to_owned(),
        partition,
        key: Some(Body::Text("order-7".to_owned())),
        value: Some(Body::Text(value.to_owned())),
        headers: vec![("traceparent".to_owned(), trace.to_owned())],
    };
    Call::Kafka { records: vec![record] }
}

#[test]
fn broker_keys_name_the_verb_and_ignore_headers_and_partitions() {
    // (call, same-key call with other headers or partition, expected prefix)
    let cases = [
        (nats("orders", "{}", false, "a"), nats("orders", "{}", false, "b"), "nats:pub:"),
        (nats("orders", "{}", true, "a"), nats("orders", "{}", true, "b"), "nats:request:"),
        (
            amqp("shop", "order.paid", "{}", "a"),
            amqp("shop", "order.paid", "{}", "b"),
            "amqp:publish:",
        ),
        (kafka("orders", 0, "{}", "a"), kafka("orders", 3, "{}", "b"), "kafka:produce:"),
    ];
    for (call, same, prefix) in cases {
        let key = call.key();
        assert!(key.as_str().starts_with(prefix), "{key}");
        assert_eq!(key, same.key(), "{call:?}");
        assert!(call.is_write(), "a publish changes state: {call:?}");
        assert_eq!(key.protocol(), call.protocol());
    }
}

#[test]
fn broker_keys_differ_when_the_message_differs() {
    let pairs = [
        (nats("orders", "1", false, "a"), nats("orders", "2", false, "a")),
        (nats("orders", "1", false, "a"), nats("refunds", "1", false, "a")),
        (nats("orders", "1", false, "a"), nats("orders", "1", true, "a")),
        (amqp("shop", "a", "1", "x"), amqp("shop", "b", "1", "x")),
        (amqp("shop", "a", "1", "x"), amqp("other", "a", "1", "x")),
        (amqp("shop", "a", "1", "x"), amqp("shop", "a", "2", "x")),
        (kafka("orders", 0, "1", "a"), kafka("orders", 0, "2", "a")),
        (kafka("orders", 0, "1", "a"), kafka("refunds", 0, "1", "a")),
    ];
    for (a, b) in pairs {
        assert_ne!(a.key(), b.key(), "{a:?} vs {b:?}");
    }
}

#[test]
fn broker_calls_keep_a_small_json_shape() {
    let call = nats("orders", "{}", false, "a");
    let text = serde_json::to_value(&call).unwrap();
    assert_eq!(text["nats"].get("request"), None, "false is left out: {text}");
    let old = json!({"nats": {"subject": "orders", "payload": {"text": "{}"}}});
    let read: Call = serde_json::from_value(old).unwrap();
    assert_eq!(read.key(), nats("orders", "{}", false, "x").key());
    let call = kafka("orders", 2, "v", "a");
    assert_eq!(serde_json::from_value::<Call>(serde_json::to_value(&call).unwrap()).unwrap(), call);
}

#[test]
fn publish_answers_are_an_ack_or_a_fault() {
    for protocol in [Protocol::Nats, Protocol::Amqp, Protocol::Kafka] {
        let parse = |value| Answer::parse(protocol, &value);
        assert_eq!(parse(json!({"ack": true})).unwrap(), Answer::Publish { ack: true });
        assert_eq!(parse(json!({"ack": false})).unwrap(), Answer::Publish { ack: false });
        assert!(matches!(parse(json!({"error": "timeout"})), Ok(Answer::Fault { .. })));
        for bad in [json!({"ack": 1}), json!({"ack": true, "x": 1}), json!(true), json!({})] {
            assert!(matches!(parse(bad.clone()), Err(RecordError::Invalid { .. })), "{bad}");
        }
    }
}
