//! The broker variables: what the proxy relays to, and what the app gets.

use std::net::SocketAddr;

use reproit_cli::urls::parse_dep;
use reproit_record::Protocol;

/// Broker values: NATS and AMQP URLs keep their login, `amqps://` asks the proxy for TLS, and
/// Kafka takes one bare bootstrap `host:port`.
#[test]
fn broker_urls_point_at_the_proxy() {
    let proxy: SocketAddr = "127.0.0.1:7416".parse().unwrap();
    let table: &[(Protocol, &str, &str, bool, &str)] = &[
        (Protocol::Nats, "nats://u:p@bus:4333", "bus:4333", false, "nats://u:p@127.0.0.1:7416"),
        (Protocol::Nats, "nats://bus", "bus:4222", false, "nats://127.0.0.1:7416"),
        (Protocol::Amqp, "amqp://g:g@mq/vh", "mq:5672", false, "amqp://g:g@127.0.0.1:7416/vh"),
        (Protocol::Amqp, "amqps://g:g@mq/vh", "mq:5671", true, "amqp://g:g@127.0.0.1:7416/vh"),
        (Protocol::Kafka, "kafka1:19092", "kafka1:19092", false, "127.0.0.1:7416"),
        (Protocol::Kafka, "kafka1", "kafka1:9092", false, "127.0.0.1:7416"),
    ];
    for (protocol, value, upstream, tls, app) in table {
        let parsed = parse_dep(*protocol, value).unwrap_or_else(|err| panic!("{value}: {err:#}"));
        assert_eq!(parsed.upstream(), *upstream, "{value}");
        assert_eq!(parsed.wants_tls(), *tls, "{value}");
        assert_eq!(parsed.app_url(proxy), *app, "{value}");
    }
    for bad in ["a:9092,b:9092", "kafka1:0", "kafka1:x"] {
        assert!(parse_dep(Protocol::Kafka, bad).is_err(), "{bad}");
    }
}
