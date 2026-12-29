//! Redis commands and replies as JSON, in the shapes of a Redis `--answer`.

use reproit_engine::wire::bytes::{float, number, readable};
use reproit_engine::wire::resp::{self, Data, Resp};
use reproit_record::Body;
use serde_json::{Map, Value, json};

use super::masker::{MASK, Masker, mask_tokens, names_secret};

/// A longer argument is a value, not a key or a field name.
const MAX_NAME_CHARS: usize = 128;

/// One reply. `None` when the bytes are not one complete RESP value.
pub fn decode(wire: &[u8]) -> Option<Value> {
    let [reply] = resp::read(wire)?.try_into().ok()?;
    value(reply)
}

fn value(Resp { kind, data }: Resp) -> Option<Value> {
    Some(match data {
        Data::Line(text) => match kind {
            b'+' => json!({"status": text}),
            b'-' => json!({"error": text}),
            b':' | b'(' => number(&text),
            b',' => text.parse().map_or_else(|_| text.into(), float),
            b'#' => (text == "t").into(),
            _ => Value::Null,
        },
        Data::Blob(bytes) if kind == b'!' => json!({"error": readable(&bytes)}),
        Data::Blob(bytes) => readable(&bytes),
        Data::Items(items) => {
            let items = items.into_iter().map(value).collect::<Option<Vec<_>>>()?;
            if kind == b'|' {
                return None;
            } else if kind != b'%' {
                return Some(items.into());
            }
            let pairs = items.as_chunks::<2>().0.iter().map(|[name, value]| {
                (name.as_str().map_or_else(|| name.to_string(), str::to_owned), value.clone())
            });
            Value::Object(pairs.collect())
        }
    })
}

/// The arguments for display, and whether they name a secret, which the reply then holds.
pub fn args(args: &[Body], masker: &Masker) -> (Vec<Value>, bool) {
    let mut secret = false;
    let shown = args.iter().enumerate().map(|(at, arg)| {
        let mut value = arg.to_bytes().map_or(Value::Null, |bytes| readable(&bytes));
        let name = value.as_str().filter(|text| at > 0 && text.len() <= MAX_NAME_CHARS);
        if secret {
            value = MASK.into();
        } else if let Some(name) = name.filter(|name| names_secret(name, masker)) {
            secret = true;
            // `token:<secret>`: the secret can be a part of the key.
            if let Some((prefix, _)) = name.split_once(':') {
                value = format!("{prefix}:{MASK}").into();
            }
        }
        masker.value(&mut value);
        value
    });
    (shown.collect(), secret)
}

/// True for a reply that says what the server did, and holds no data.
fn is_status(map: &Map<String, Value>) -> bool {
    let is = |name: &str, texts: &[&str]| {
        map.get(name).and_then(Value::as_str).is_some_and(|text| texts.contains(&text))
    };
    map.len() == 1 && (map.contains_key("error") || is("status", &["OK", "QUEUED", "PONG"]))
}

/// Masks a reply. A list can hold names and values in turn, as `HGETALL` does.
pub fn mask(value: &mut Value, secret: bool, by_token: bool, masker: &Masker) {
    match value {
        Value::Array(items) => {
            let mut after_name = false;
            for item in items {
                let is_name = item.as_str().is_some_and(|text| masker.blocks(text));
                mask(item, secret || after_name, by_token, masker);
                after_name = is_name;
            }
        }
        Value::Object(map) if is_status(map) => {}
        Value::Null | Value::Bool(_) => {}
        _ if secret => *value = MASK.into(),
        _ if by_token => mask_tokens(value),
        _ => {}
    }
    masker.value(value);
}
