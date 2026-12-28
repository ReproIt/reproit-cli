//! What the app gets from a capture, by its place, and what is recorded when the app sends it on.
//! In replay, both must still be the same text.

use std::collections::BTreeMap;

use reproit_capsule::{Known, Redactor};
use reproit_record::{Body, Call, Capture, Effect, PgStep, Reply};
use serde_json::Value;

use crate::dst::Rng;

/// `value` as a client prints it: any order of the names, with or without spaces, and perhaps with
/// escapes that JSON does not need.
pub fn printed(rng: &mut Rng, value: &Value) -> String {
    let (space, ascii) = (rng.chance(50), rng.chance(30));
    print(rng, value, if space { " " } else { "" }, ascii)
}

fn print(rng: &mut Rng, value: &Value, space: &str, ascii: bool) -> String {
    let string = |text: &str| {
        let text = Value::from(text).to_string();
        let plain = |c: char| if ascii { !matches!(c, '/' | 'é' | 'ж') } else { true };
        text.chars().fold(String::new(), |out, c| {
            if plain(c) {
                out + c.encode_utf8(&mut [0; 4])
            } else {
                format!("{out}\\u{:04x}", u32::from(c))
            }
        })
    };
    match value {
        Value::Object(map) => {
            let mut fields: Vec<String> = map
                .iter()
                .map(|(name, value)| {
                    format!("{}:{space}{}", string(name), print(rng, value, space, ascii))
                })
                .collect();
            rng.shuffle(&mut fields);
            format!("{{{}}}", fields.join(&format!(",{space}")))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(|v| print(rng, v, space, ascii)).collect();
            format!("[{}]", items.join(&format!(",{space}")))
        }
        Value::String(text) => string(text),
        other => other.to_string(),
    }
}

/// Each text that the app can send on, by its place.
type Got = BTreeMap<String, String>;

fn json(got: &mut Got, at: &str, value: &Value) {
    match value {
        Value::Object(map) => map.iter().for_each(|(k, v)| json(got, &format!("{at}/{k}"), v)),
        Value::Array(items) => {
            items.iter().enumerate().for_each(|(n, v)| json(got, &format!("{at}/{n}"), v));
        }
        Value::String(text) => {
            got.insert(at.to_owned(), text.clone());
            if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text) {
                json(got, &format!("{at}!"), &inner);
            }
        }
        Value::Number(number) => drop(got.insert(at.to_owned(), number.to_string())),
        _ => {}
    }
}

fn pairs(got: &mut Got, at: &str, text: &str) {
    for (n, pair) in text.split('&').enumerate() {
        let value = pair.split_once('=').map_or("", |(_, value)| value);
        got.insert(format!("{at}{n}"), decoded(value));
    }
}

fn decoded(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'%' => {
                let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
                u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap()
            }
            b'+' => b' ',
            byte => byte,
        });
    }
    String::from_utf8(out).unwrap()
}

fn message(got: &mut Got, at: &str, headers: &[(String, String)], body: &Body) {
    for (n, (_, value)) in headers.iter().enumerate() {
        got.insert(format!("{at} header {n}"), value.clone());
    }
    let text = body.as_text().unwrap();
    match serde_json::from_str::<Value>(text) {
        Ok(value) => json(got, &format!("{at} body"), &value),
        Err(_) if headers.iter().any(|(_, value)| value.contains("urlencoded")) => {
            pairs(got, &format!("{at} form"), text);
        }
        Err(_) => drop(got.insert(format!("{at} text"), text.to_owned())),
    }
}

fn received(capture: &Capture, inbound_only: bool) -> Got {
    let mut got = Got::new();
    message(&mut got, "request", &capture.request.headers, &capture.request.body);
    pairs(&mut got, "query", capture.request.target.split_once('?').unwrap().1);
    if inbound_only {
        return got;
    }
    for (name, values) in &capture.ticks.values {
        json(&mut got, name, &Value::Array(values.clone()));
    }
    if let Reply::Http { headers, body, .. } = &capture.effects[0].reply {
        message(&mut got, "reply", headers, body);
    }
    got
}

/// The calls that send `text` on, one for each kind of place.
fn calls(text: &str) -> [Call; 4] {
    let body = Body::Text(text.to_owned());
    let step =
        PgStep { sql: "SELECT $1".into(), params: vec![Some(body.clone())], ..PgStep::default() };
    let http = Call::Http {
        method: "POST".into(),
        url: "http://api/".into(),
        headers: Vec::new(),
        body: body.clone(),
    };
    let doc = Body::from_bytes(&bson(text));
    [
        http,
        Call::Postgres { steps: vec![step] },
        Call::Redis { args: vec![body] },
        Call::Mongo { db: "a".into(), command: "insert".into(), doc },
    ]
}

/// `{"note": text}` in BSON.
fn bson(text: &str) -> Vec<u8> {
    let value_len = i32::try_from(text.len() + 1).unwrap();
    let body = [b"\x02note\0", &value_len.to_le_bytes()[..], text.as_bytes(), b"\0\0"].concat();
    let len = i32::try_from(body.len() + 4).unwrap();
    [&len.to_le_bytes()[..], &body].concat()
}

fn reply(call: &Call) -> Reply {
    let wire = Body::default();
    match call {
        Call::Http { .. } => {
            Reply::Http { status: 200, headers: Vec::new(), body: wire, trailers: Vec::new() }
        }
        Call::Postgres { .. } => Reply::Postgres { wire },
        Call::Redis { .. } => Reply::Redis { wire },
        _ => Reply::Mongo { wire },
    }
}

/// Sends on all that the app got, redacts, and compares each call with the one of the replay. There
/// the app gets the redacted texts, and the exact ones from a database.
pub fn assert_replays(capture: &mut Capture, redactor: &Redactor, inbound_only: bool) {
    let before = received(capture, inbound_only);
    // The app can only get an exact secret from a reply that the capture holds.
    let rows = before.values().map(String::as_str).collect::<Vec<_>>().join("\0");
    let wire = Body::from_bytes(rows.as_bytes());
    let [_, query, ..] = calls("7");
    capture.effects.push(Effect::new(query, Reply::Postgres { wire }));
    let first = capture.effects.len();
    for call in before.values().flat_map(|text| calls(text)) {
        let reply = reply(&call);
        capture.effects.push(Effect::new(call, reply));
    }
    redactor.redact(capture);
    let after = received(capture, inbound_only);
    let known = Known::of(capture);
    let recorded = capture.effects[first..].as_chunks::<4>().0;
    for ((place, exact), recorded) in before.iter().zip(recorded) {
        // A name can hold a secret, and a list under a blocked name becomes one placeholder.
        for given in after.get(place).into_iter().chain([exact]) {
            for (live, recorded) in calls(given).iter().zip(recorded) {
                let [live, recorded] = [live, &recorded.call].map(|call| known.comparable(call));
                assert_eq!(live, recorded, "{place}: {exact:?}\n got {given:?}");
            }
        }
    }
    for effect in &capture.effects[first..] {
        effect.validate().unwrap();
    }
}
