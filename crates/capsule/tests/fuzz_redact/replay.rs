//! What the app gets from a capture, by its place, and what is recorded when the app sends it on.
//! In replay, both must still be the same text.

use std::collections::BTreeMap;

use reproit_capsule::Redactor;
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

/// The strings, the numbers, and the bytes between them of the object or list in `text`.
fn pieces(text: &str) -> Option<Vec<&str>> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    if !value.is_object() && !value.is_array() {
        return None;
    }
    let (mut out, mut rest) = (Vec::new(), text);
    while let Some(first) = rest.chars().next() {
        let end = match first {
            '"' => {
                let mut escaped = false;
                let end = rest.char_indices().skip(1).find(|(_, c)| {
                    let end = *c == '"' && !escaped;
                    escaped = *c == '\\' && !escaped;
                    end
                });
                end.unwrap().0 + 1
            }
            '-' | '0'..='9' => rest.find([',', ']', '}', ' ']).unwrap(),
            _ => first.len_utf8(),
        };
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some(out)
}

/// True when `sent` is `given` byte for byte, except that a secret under 8 bytes is exact in `sent`.
/// It stays so outside its field (see "What stays exact" in `docs/security.md`).
fn same(before: &str, given: &str, sent: &str) -> bool {
    if sent == given {
        return true;
    }
    let [Some(before), Some(given), Some(sent)] = [before, given, sent].map(pieces) else {
        return same_text(before, given, sent);
    };
    before.len() == given.len()
        && given.len() == sent.len()
        && before.iter().zip(given).zip(sent).all(|((before, given), sent)| {
            let [before, plain, exact] = [*before, given, sent].map(plain);
            given == sent || (plain != exact && same(&before, &plain, &exact))
        })
}

fn plain(piece: &str) -> String {
    serde_json::from_str(piece).unwrap_or_else(|_| piece.to_owned())
}

/// Goes through the placeholders of `given`. Each one is in `sent` too, or stands for a short part.
fn same_text(before: &str, given: &str, sent: &str) -> bool {
    let Some(at) = given.find("tok_") else { return before == given && given == sent };
    let (Some(before), Some(sent)) =
        (before.strip_prefix(&given[..at]), sent.strip_prefix(&given[..at]))
    else {
        return false;
    };
    let (token, given) = given[at..].split_at(20);
    let ends = (0..=before.len()).filter(|end| before.is_char_boundary(*end));
    let sent_token = sent.strip_prefix(token);
    ends.into_iter().any(|end| {
        let (secret, before) = before.split_at(end);
        let exact = sent.strip_prefix(secret).filter(|_| (1..8).contains(&end));
        [sent_token, exact].into_iter().flatten().any(|sent| same_text(before, given, sent))
    })
}

/// Sends on all that the app got, redacts, and compares each copy with what replay gives the app.
pub fn assert_replays(capture: &mut Capture, redactor: &Redactor, inbound_only: bool) {
    let before = received(capture, inbound_only);
    let sent: Vec<Body> = before.values().map(|text| Body::Text(text.clone())).collect();
    let step = PgStep {
        sql: "SELECT $1".into(),
        params: sent.iter().cloned().map(Some).collect(),
        ..PgStep::default()
    };
    let reply = Reply::Redis { wire: Body::default() };
    let postgres = Reply::Postgres { wire: Body::default() };
    let first = capture.effects.len();
    capture.effects.push(Effect::new(Call::Postgres { steps: vec![step] }, postgres));
    capture.effects.push(Effect::new(Call::Redis { args: sent.clone() }, reply));
    capture.effects.extend(sent.iter().map(|body| {
        let call = Call::Http {
            method: "POST".into(),
            url: "http://api/".into(),
            headers: Vec::new(),
            body: body.clone(),
        };
        let reply = Reply::Http {
            status: 200,
            headers: Vec::new(),
            body: Body::default(),
            trailers: Vec::new(),
        };
        Effect::new(call, reply)
    }));
    redactor.redact(capture);
    let after = received(capture, inbound_only);
    let effects = &capture.effects[first..];
    let Call::Postgres { steps } = &effects[0].call else { unreachable!() };
    let Call::Redis { args } = &effects[1].call else { unreachable!() };
    for (n, (place, before)) in before.iter().enumerate() {
        // A name can hold a secret, and a list under a blocked name becomes one placeholder.
        let Some(given) = after.get(place) else { continue };
        let Call::Http { body, .. } = &effects[n + 2].call else { unreachable!() };
        for sent in [steps[0].params[n].as_ref().unwrap(), &args[n], body] {
            let sent = sent.as_text().unwrap();
            assert!(
                same(before, given, sent),
                "{place}: {before:?}\n got {given:?}\nsent {sent:?}"
            );
        }
    }
    for effect in effects {
        effect.validate().unwrap();
    }
}
