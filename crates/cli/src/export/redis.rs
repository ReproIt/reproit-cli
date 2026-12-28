//! Redis replies with synthetic values. The RESP type of each part stays, and each length follows
//! its new text.

use anyhow::{Context, Result, bail, ensure};
use reproit_engine::wire::bytes::plain_text;
use reproit_engine::wire::resp::{self, Data, Resp};
use reproit_record::Body;

use super::scrubber::Scrubber;

/// Status texts and error codes that a client library reads.
const STATUS: [&str; 4] = ["OK", "QUEUED", "PONG", "Background saving started"];
/// Commands whose reply has names and values in turn.
const PAIRS: [&str; 3] = ["HGETALL", "CONFIG", "HELLO"];

/// The arguments of a command. The app never reads them, so binary ones are replaced too.
pub fn args(s: &mut Scrubber, args: &mut [Body]) {
    let name = args.first().and_then(Body::as_text).unwrap_or_default().to_ascii_uppercase();
    for (at, arg) in args.iter_mut().enumerate() {
        // The digest of a script is the name that a later run of the script has.
        if (at == 0 && s.is_name(&name)) || (at == 1 && name == "EVALSHA") {
            continue;
        }
        *arg = Body::Text(match arg {
            Body::Text(text) if plain_text(text.as_bytes()).is_some() => {
                let secret = matches!(name.as_str(), "AUTH" | "HELLO") && at > 1 || name == "AUTH";
                if secret { s.token(text) } else { s.text("", text) }
            }
            Body::Text(text) | Body::B64(text) => s.opaque(text),
        });
    }
}

/// # Errors
/// The reply holds bytes that are no text, so they cannot be made safe.
pub fn reply(s: &mut Scrubber, wire: &[u8], args: &[Body]) -> Result<Vec<u8>> {
    let text = |at: usize| args.get(at).and_then(Body::as_text).unwrap_or_default();
    let command = text(0).to_ascii_uppercase();
    // `HGET user:1 email` names its value, and `GET session` does too.
    let name = if command == "HGET" { text(2) } else { "" };
    let pairs = PAIRS.contains(&command.as_str());
    let mut out = Vec::new();
    // A push or an attribute can come before the reply.
    for mut reply in resp::read(wire).context("the Redis reply cannot be read")? {
        value(s, &mut reply, name, pairs)?;
        reply.write(&mut out);
    }
    Ok(out)
}

/// Replaces one value, and returns its old text when it can be the name of the next one. With
/// `pairs`, a list has names and values in turn, and a text is a name.
fn value(s: &mut Scrubber, part: &mut Resp, name: &str, pairs: bool) -> Result<Option<String>> {
    let (kind, is_map) = (part.kind, part.is_map());
    match &mut part.data {
        Data::Line(text) => match kind {
            b'+' if !STATUS.contains(&text.as_str()) => *text = s.text(name, text),
            b'-' => *text = error(s, text),
            b':' | b'(' | b',' => {
                let private = s.is_private(name);
                *text = s.number(text, private, true).unwrap_or_else(|| text.clone());
            }
            _ => {}
        },
        Data::Blob(bytes) => {
            let Some(text) = plain_text(bytes).map(str::to_owned) else {
                bail!("a Redis value is binary, so it cannot be made safe")
            };
            let new = match kind {
                b'!' => error(s, &text),
                b'=' => text.get(..4).unwrap_or("txt:").to_owned() + &s.opaque(&text),
                _ if pairs => s.name(&text),
                _ => s.text(name, &text),
            };
            *bytes = new.into_bytes();
            return Ok(Some(text));
        }
        Data::Items(items) => {
            // It would hide which text of a map is a name.
            ensure!(items.iter().all(|item| item.kind != b'|'), "a Redis value has an attribute");
            let mut before = String::new();
            for (at, item) in items.iter_mut().enumerate() {
                let in_turn = is_map || pairs;
                let is_name = in_turn && at % 2 == 0;
                let under = match in_turn {
                    true if is_name => "",
                    true => &before,
                    false => name,
                };
                before = value(s, item, under, is_name)?.unwrap_or_default();
            }
        }
    }
    Ok(None)
}

/// An error keeps its code, such as `WRONGTYPE`.
fn error(s: &mut Scrubber, text: &str) -> String {
    let (code, rest) = text.split_once(' ').unwrap_or((text, ""));
    let known = !code.is_empty() && code.bytes().all(|b| b.is_ascii_uppercase());
    if !known {
        return "ERR ".to_owned() + &s.opaque(text);
    }
    if rest.is_empty() { code.to_owned() } else { format!("{code} {}", s.opaque(rest)) }
}
