//! Secrets in Redis, `MongoDB`, broker, and HTTP calls, and in kept answers.

use bson::{Binary, Bson, doc, spec::BinarySubtype};
use reproit_record::{Body, Call, Capture, Effect, KafkaRecord, RedisValue, Reply};
use serde_json::{Value, json};

use crate::Case;
use crate::build;
use crate::secret::percent;

fn bytes(text: String) -> RedisValue {
    RedisValue::Bulk(text.into_bytes())
}

pub fn redis(case: &mut Case) -> Effect {
    let (name, secret) = (case.name(), case.secret().text);
    let keep = || RedisValue::Bulk(b"keep".to_vec());
    let ok = RedisValue::Simple("OK".into());
    match case.rng.below(8) {
        0 => build::redis(&["HGET", "u:1", name], &bytes(secret)),
        1 => build::redis(&["HSET", "u:1", "n", "keep", name, &secret], &RedisValue::Int(1)),
        2 => build::redis(
            &["HMGET", "u:1", "n", name],
            &RedisValue::Array(vec![keep(), bytes(secret)]),
        ),
        3 => {
            let fields = vec![bytes("n".into()), keep(), bytes(name.into()), bytes(secret)];
            let all = RedisValue::Array(fields);
            let reply =
                if case.rng.chance(50) { all } else { RedisValue::Array(vec![keep(), all]) };
            build::redis(&["HGETALL", "u:1"], &reply)
        }
        4 => build::redis(&["SET", &format!("{name}:{secret}"), &secret], &ok),
        5 => {
            // A map of the RESP3 protocol.
            let mut effect = build::redis(&["HGETALL", "u:1"], &RedisValue::Null);
            let text = |text: &str| format!("${}\r\n{text}\r\n", text.len());
            let wire =
                format!("%2\r\n{}{}{}{}", text("n"), text("keep"), text(name), text(&secret));
            effect.reply = Reply::Redis { wire: Body::from_bytes(wire.as_bytes()) };
            effect
        }
        6 => build::redis(&["SET", "a", &case.neutral()], &ok),
        _ => build::redis(&["GET", "a"], &bytes(case.neutral())),
    }
}

fn bson_secret(case: &mut Case) -> Bson {
    match case.json_value() {
        Value::Number(number) => Bson::Int64(number.as_i64().unwrap()),
        Value::String(text) if case.rng.chance(20) => {
            Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: text.into_bytes() })
        }
        value => Bson::String(value.as_str().unwrap().to_owned()),
    }
}

pub fn mongo(case: &mut Case) -> Effect {
    let name = case.name();
    let blob = Binary { subtype: BinarySubtype::Generic, bytes: case.neutral().into_bytes() };
    let mut row = doc! {"_id": 7, "note": case.neutral(), "blob": blob};
    row.insert(name, bson_secret(case));
    let found =
        |row: bson::Document| doc! {"cursor": {"firstBatch": [row], "ns": "a.u"}, "ok": 1.0};
    match case.rng.below(5) {
        0 => build::mongo(&doc! {"insert": "u", "documents": [row]}, &doc! {"n": 1, "ok": 1.0}),
        1 => {
            let filter = doc! {name: {"$in": [bson_secret(case)]}};
            build::mongo(&doc! {"find": "u", "filter": filter}, &found(row))
        }
        2 => {
            let fields = doc! {"p": {"$toLower": format!("$user.{name}")}};
            let command = doc! {"aggregate": "u", "pipeline": [{"$project": fields}]};
            build::mongo(&command, &found(doc! {"p": bson_secret(case)}))
        }
        3 => {
            let expr = doc! {"$expr": {"$eq": [format!("${name}"), case.secret().text]}};
            build::mongo(&doc! {"find": "u", "filter": expr}, &found(row))
        }
        _ => {
            let text = format!(
                "E11000 duplicate key error index: {name}_1 dup key: {{ {name}: \
                \"{}\" }}",
                crate::secret::json_escaped(&case.secret().text)
            );
            let error = doc! {"index": 0, "code": 11000, "errmsg": text};
            build::mongo(
                &doc! {"insert": "u", "documents": [row]},
                &doc! {"n": 0, "writeErrors": [error], "ok": 1.0},
            )
        }
    }
}

/// Header, and a payload in JSON or text.
fn message(case: &mut Case) -> (Vec<(String, String)>, Body) {
    let body = if case.rng.chance(70) { case.object().to_string() } else { case.neutral() };
    let key = crate::secret::Secret::new(case.rng, crate::Kind::Long);
    let headers = vec![("x-api-key".into(), case.plant(&key)), ("x-note".into(), case.sentence())];
    (headers, Body::from_bytes(body.as_bytes()))
}

pub fn broker(case: &mut Case) -> Effect {
    let (headers, body) = message(case);
    match case.rng.below(3) {
        0 => Effect::new(
            Call::Nats { subject: "a".into(), headers, payload: body, request: false },
            Reply::Nats { wire: Body::default() },
        ),
        1 => Effect::new(
            Call::Amqp { exchange: "a".into(), routing_key: "b".into(), headers, body },
            Reply::Amqp { wire: Body::default() },
        ),
        _ => {
            let record = json!({"topic": "a", "partition": 0, "key": null, "value": body,
                "headers": headers});
            let record: KafkaRecord = serde_json::from_value(record).unwrap();
            let reply = Reply::Kafka { wire: Body::default(), version: 9 };
            Effect::new(Call::Kafka { records: vec![record] }, reply)
        }
    }
}

pub fn http(case: &mut Case) -> Effect {
    let (headers, body) = message(case);
    let (mut reply_headers, reply) = message(case);
    let cookie = crate::secret::Secret::new(case.rng, crate::Kind::Long);
    reply_headers.push(("Set-Cookie".into(), format!("sid={}; Path=/", case.plant(&cookie))));
    let (name, secret) = (case.name(), percent(&case.secret().text));
    let url = format!("https://api.example/{}?n=1&{name}={secret}", percent(&case.sentence()));
    let call = Call::Http { method: "POST".into(), url, headers, body };
    let trailers = vec![("x-token".into(), case.sentence())];
    Effect::new(call, Reply::Http { status: 200, headers: reply_headers, body: reply, trailers })
}

/// An answer that a developer kept for the first call, in the shape of its protocol.
pub fn answers(case: &mut Case, capture: &mut Capture) {
    let Some(effect) = capture.effects.first() else { return };
    let (name, secret) = (case.name(), case.json_value());
    let answer = match &effect.call {
        Call::Postgres { steps } if case.select(&steps[0].sql).is_some() => {
            case.select(&steps[0].sql).unwrap()
        }
        Call::Mysql { sql, .. } | Call::Mssql { sql, .. } if case.select(sql).is_some() => {
            case.select(sql).unwrap()
        }
        Call::Postgres { .. } | Call::Mysql { .. } | Call::Mssql { .. } => {
            json!({"columns": ["a", name], "rows": [[case.neutral(), secret]]})
        }
        Call::Redis { args } if args[0].as_text() == Some("HGET") => secret,
        Call::Redis { .. } => json!([case.neutral(), name, secret]),
        _ => return,
    };
    capture.answers.insert(effect.key.clone(), answer);
}
