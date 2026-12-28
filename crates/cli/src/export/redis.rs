//! Redis replies with synthetic values. The RESP type of each part stays, and each length follows
//! its new text.

use anyhow::{Context, Result, bail};
use reproit_record::Body;

use super::pg::plain_text;
use super::scrubber::Scrubber;

const MAX_DEPTH: usize = 32;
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
    let (mut rest, mut out) = (wire, Vec::new());
    let pairs = PAIRS.contains(&command.as_str());
    let mut reader = Reader { s, rest: &mut rest, out: &mut out };
    reader.value(name, pairs, 0)?;
    // A push or an attribute can come before the reply.
    while !reader.rest.is_empty() {
        reader.value(name, pairs, 0)?;
    }
    Ok(out)
}

struct Reader<'a, 'b> {
    s: &'a mut Scrubber,
    rest: &'a mut &'b [u8],
    out: &'a mut Vec<u8>,
}

impl Reader<'_, '_> {
    fn line(&mut self, kind: u8, text: &str) {
        self.out.push(kind);
        self.out.extend(text.as_bytes());
        self.out.extend(b"\r\n");
    }

    /// Copies one value, and returns its text when it can be the name of the next one.
    fn value(&mut self, name: &str, pairs: bool, depth: usize) -> Result<Option<String>> {
        let bad = "the Redis reply cannot be read";
        let end = self.rest.windows(2).position(|w| w == b"\r\n").context(bad)?;
        let kind = *self.rest.first().filter(|_| depth <= MAX_DEPTH && end > 0).context(bad)?;
        let text = std::str::from_utf8(&self.rest[1..end]).context(bad)?.to_owned();
        *self.rest = &self.rest[end + 2..];
        match kind {
            b'+' => {
                let known = STATUS.contains(&text.as_str());
                let new = if known { text } else { self.s.text(name, &text) };
                self.line(kind, &new);
            }
            b'-' => {
                let new = error(self.s, &text);
                self.line(kind, &new);
            }
            b':' | b'(' | b',' => {
                let private = self.s.is_private(name);
                let new = self.s.number(&text, private, true).unwrap_or(text);
                self.line(kind, &new);
            }
            b'#' | b'_' => self.line(kind, &text),
            b'$' | b'*' if text == "-1" => self.line(kind, &text),
            b'$' | b'!' | b'=' => {
                let len: usize = text.parse().context(bad)?;
                let bytes = self.rest.get(..len).context(bad)?;
                *self.rest = self.rest[len..].strip_prefix(b"\r\n").context(bad)?;
                let Some(text) = plain_text(bytes) else {
                    bail!("a Redis value is binary, so it cannot be made safe")
                };
                let new = match kind {
                    b'!' => error(self.s, text),
                    b'=' => text.get(..4).unwrap_or("txt:").to_owned() + &self.s.opaque(text),
                    _ if pairs => self.s.name(text),
                    _ => self.s.text(name, text),
                };
                self.line(kind, &new.len().to_string());
                self.out.extend(new.as_bytes());
                self.out.extend(b"\r\n");
                return Ok(Some(text.to_owned()));
            }
            b'*' | b'~' | b'>' | b'%' | b'|' => {
                let map = matches!(kind, b'%' | b'|');
                let count: usize = text.parse().context(bad)?;
                self.line(kind, &text);
                let mut before = String::new();
                for at in 0..count.saturating_mul(if map { 2 } else { 1 }) {
                    let is_name = (map || pairs) && at % 2 == 0;
                    let under = if is_name { "" } else { &before };
                    let under = if map || pairs { under } else { name }.to_owned();
                    before = self.value(&under, is_name, depth + 1)?.unwrap_or_default();
                }
            }
            _ => bail!(bad),
        }
        Ok(None)
    }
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
