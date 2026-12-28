use std::collections::BTreeMap;

use reproit_capsule::{Cipher, CipherError, Redactor, try_random};
use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, FORMAT, HttpRequest, KafkaRecord, Kind,
    OpId, Origin, Outcome, Protocol, Reply, Ticks,
};

fn capture(token: &str) -> Capture {
    let call = Call::Http {
        method: "GET".to_owned(),
        url: format!("https://api.example.com/v1?token={token}"),
        headers: Vec::new(),
        body: Body::default(),
    };
    // The secret is found in the reply, then spread into the call that carries it.
    let body = Body::Text(format!(r#"{{"token":"{token}"}}"#));
    let reply = Reply::Http { status: 200, headers: Vec::new(), body, trailers: Vec::new() };
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_700_000_000_000, 7),
        recorded_at_ms: 1_700_000_000_000,
        op_id: OpId::try_from("op1".to_owned()).unwrap(),
        status: CaptureStatus::Failed,
        request: HttpRequest {
            method: "GET".to_owned(),
            target: "/".to_owned(),
            headers: Vec::new(),
            body: Body::default(),
        },
        job: None,
        outcome: Outcome::new(500, None),
        effects: vec![Effect::new(call, reply)],
        boot: Vec::new(),
        support: Vec::new(),
        ticks: Ticks::default(),
        trace_id: None,
        parent_op_id: None,
        service: None,
        origin: Origin::Recorded,
        kind: Kind::Failure,
        answers: BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: BTreeMap::new(),
    }
}

#[test]
fn a_sealed_capture_opens_only_under_its_key() {
    let (key, other) = (Cipher::generate(), Cipher::generate());
    let sealed = key.try_seal(b"plain").unwrap();
    assert!(sealed.starts_with(b"RPIT1"));
    assert_eq!(key.open(&sealed).unwrap(), b"plain");
    assert!(matches!(other.open(&sealed), Err(CipherError::Sealed(_))));
}

#[test]
fn a_fixed_key_gives_the_same_placeholder_and_a_valid_effect_key() {
    let redact = |key: [u8; 32]| {
        let mut cap = capture("s3cr3t-value-123");
        Redactor::new(&[], &[]).redact_with_key(&mut cap, key);
        cap
    };
    let key = try_random().unwrap();
    let (a, b) = (redact(key), redact(key));
    assert_eq!(a, b);
    let Call::Http { url, .. } = &a.effects[0].call else { unreachable!() };
    assert!(!url.contains("s3cr3t") && url.contains("tok_"));
    a.effects[0].validate().unwrap();
}

#[test]
fn http2_trailers_are_redacted_like_headers() {
    let mut cap = capture("s3cr3t-value-123");
    let Reply::Http { trailers, .. } = &mut cap.effects[0].reply else { unreachable!() };
    trailers.push(("x-session".to_owned(), "trailer-secret-456".to_owned()));
    trailers.push(("grpc-message".to_owned(), "bad token s3cr3t-value-123".to_owned()));
    let redactor = Redactor::new(&["x-session".to_owned()], &[]);
    redactor.redact_with_key(&mut cap, try_random().unwrap());
    let Reply::Http { trailers, .. } = &cap.effects[0].reply else { unreachable!() };
    let text = format!("{trailers:?}");
    assert!(!text.contains("trailer-secret") && !text.contains("s3cr3t"), "{text}");
}

#[test]
fn broker_headers_and_payloads_are_redacted_like_http_calls() {
    let token = "s3cr3t-value-123";
    let mut cap = capture(token);
    let headers = vec![("authorization".to_owned(), "Bearer live-key-789".to_owned())];
    let call = Call::Nats {
        subject: "orders".to_owned(),
        headers: headers.clone(),
        payload: Body::Text(format!(r#"{{"note":"{token}"}}"#)),
        request: false,
    };
    let record = KafkaRecord {
        topic: "orders".to_owned(),
        partition: 0,
        key: None,
        value: Some(Body::Text(format!("token {token}"))),
        headers: headers.clone(),
    };
    let amqp = Call::Amqp {
        exchange: String::new(),
        routing_key: "orders".to_owned(),
        headers,
        body: Body::Text(token.to_owned()),
    };
    let kafka = Call::Kafka { records: vec![record] };
    for call in [call, amqp, kafka] {
        let reply = match call.protocol() {
            Protocol::Kafka => Reply::Kafka { version: 7, wire: Body::default() },
            Protocol::Amqp => Reply::Amqp { wire: Body::default() },
            _ => Reply::Nats { wire: Body::default() },
        };
        cap.effects.push(Effect::new(call, reply));
    }
    Redactor::new(&[], &[]).redact_with_key(&mut cap, try_random().unwrap());
    for effect in &cap.effects[1..] {
        let text = serde_json::to_string(&effect.call).unwrap();
        assert!(!text.contains("live-key") && !text.contains("s3cr3t"), "{text}");
        assert!(text.contains("Bearer tok_"), "{text}");
        effect.validate().unwrap();
    }
}
