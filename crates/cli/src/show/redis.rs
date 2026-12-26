//! Redis commands and replies as JSON, in the shapes of a Redis `--answer`.

use reproit_engine::Redactor;
use reproit_record::Body;
use serde_json::{Map, Value, json};

use super::bytes::{float, number, readable};
use super::mask::{MASK, mask_text, mask_tokens};

const MAX_DEPTH: usize = 32;
/// A longer argument is a value, not a key or a field name.
const MAX_NAME_CHARS: usize = 128;

/// One reply. `None` when the bytes are not one complete RESP value.
pub fn decode(wire: &[u8]) -> Option<Value> {
    let mut rest = wire;
    let value = value(&mut rest, 0)?;
    rest.is_empty().then_some(value)
}

fn line<'a>(rest: &mut &'a [u8]) -> Option<(u8, &'a str)> {
    let end = rest.windows(2).position(|w| w == b"\r\n")?;
    let text = std::str::from_utf8(rest.get(1..end)?).ok()?;
    let kind = rest[0];
    *rest = &rest[end + 2..];
    Some((kind, text))
}

fn value(rest: &mut &[u8], depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let (kind, text) = line(rest)?;
    let mut items =
        |count: usize| (0..count).map(|_| value(rest, depth + 1)).collect::<Option<Vec<_>>>();
    Some(match kind {
        b'+' => json!({"status": text}),
        b'-' => json!({"error": text}),
        b':' | b'(' => number(text),
        b',' => text.parse().map_or_else(|_| text.into(), float),
        b'#' => (text == "t").into(),
        b'_' => Value::Null,
        b'$' | b'*' if text == "-1" => Value::Null,
        b'$' | b'!' | b'=' => {
            let bytes = rest.get(..text.parse().ok()?)?;
            *rest = rest[bytes.len()..].strip_prefix(b"\r\n")?;
            if kind == b'!' { json!({"error": readable(bytes)}) } else { readable(bytes) }
        }
        b'*' | b'~' | b'>' => items(text.parse().ok()?)?.into(),
        b'%' => {
            let flat = items(text.parse::<usize>().ok()?.checked_mul(2)?)?;
            let pairs = flat.as_chunks::<2>().0.iter().map(|pair| {
                let name = pair[0].as_str().map_or_else(|| pair[0].to_string(), str::to_owned);
                (name, pair[1].clone())
            });
            Value::Object(pairs.collect::<Map<_, _>>())
        }
        _ => return None,
    })
}

/// The arguments for display, and whether they name a secret, which the reply then holds.
pub fn args(args: &[Body], redactor: &Redactor) -> (Vec<Value>, bool) {
    let mut secret = false;
    let shown = args.iter().enumerate().map(|(at, arg)| {
        let mut value = arg.to_bytes().map_or(Value::Null, |bytes| readable(&bytes));
        let name = value.as_str().filter(|text| at > 0 && text.len() <= MAX_NAME_CHARS);
        if secret {
            value = MASK.into();
        } else if let Some(name) = name.filter(|name| redactor.blocks(name)) {
            secret = true;
            // `token:<secret>`: the secret can be a part of the key.
            if let Some((prefix, _)) = name.split_once(':') {
                value = format!("{prefix}:{MASK}").into();
            }
        }
        mask_text(&mut value, redactor);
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
pub fn mask(value: &mut Value, secret: bool, by_token: bool, redactor: &Redactor) {
    match value {
        Value::Array(items) => {
            let mut after_name = false;
            for item in items {
                let is_name = item.as_str().is_some_and(|text| redactor.blocks(text));
                mask(item, secret || after_name, by_token, redactor);
                after_name = is_name;
            }
        }
        Value::Object(map) if is_status(map) => {}
        Value::Null | Value::Bool(_) => {}
        _ if secret => *value = MASK.into(),
        _ if by_token => mask_tokens(value),
        _ => {}
    }
    mask_text(value, redactor);
}
