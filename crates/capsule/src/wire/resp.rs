//! Redis replies (RESP2 and RESP3) as a tree that keeps the type of each part.

use super::bytes::Bytes;

const MAX_DEPTH: usize = 64;

/// One reply, or one part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resp {
    /// The type byte, such as `$`.
    pub kind: u8,
    pub data: Data,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    /// A status, an error, a number, a boolean, or a null (`-1` in RESP2).
    Line(String),
    Blob(Vec<u8>),
    /// The items of a list. A map has its names and values in turn. An attribute (`|`) stands
    /// before the item that it describes, and does not count as one.
    Items(Vec<Resp>),
}

impl Resp {
    /// True for a map, whose items are names and values in turn.
    #[must_use]
    pub fn is_map(&self) -> bool {
        matches!(self.kind, b'%' | b'|')
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        let mut line = |text: &str| {
            out.push(self.kind);
            out.extend([text.as_bytes(), b"\r\n"].concat());
        };
        match &self.data {
            Data::Line(text) => line(text),
            Data::Blob(bytes) => {
                line(&bytes.len().to_string());
                out.extend([bytes, &b"\r\n"[..]].concat());
            }
            Data::Items(items) => {
                let count = items.iter().filter(|item| item.kind != b'|').count();
                line(&(count / if self.is_map() { 2 } else { 1 }).to_string());
                for item in items {
                    item.write(out);
                }
            }
        }
    }
}

/// Every value in `wire`. A push or an attribute can come before the reply.
#[must_use]
pub fn read(wire: &[u8]) -> Option<Vec<Resp>> {
    let (mut b, mut out) = (Bytes(wire), Vec::new());
    while !b.0.is_empty() {
        out.push(value(&mut b, 0)?);
    }
    Some(out)
}

fn value(b: &mut Bytes, depth: usize) -> Option<Resp> {
    let end = b.0.windows(2).position(|pair| pair == b"\r\n").filter(|_| depth <= MAX_DEPTH)?;
    let (kind, text) = b.take(end)?.split_first()?;
    let text = std::str::from_utf8(text).ok()?;
    b.take(2)?;
    let count = || text.parse::<usize>().ok();
    let items = |b: &mut Bytes, mut count: usize| {
        let mut out = Vec::new();
        while count > 0 {
            let item = value(b, depth + 1)?;
            count -= usize::from(item.kind != b'|');
            out.push(item);
        }
        Some(Data::Items(out))
    };
    let data = match kind {
        b'+' | b'-' | b':' | b'(' | b',' | b'#' | b'_' => Data::Line(text.to_owned()),
        b'$' | b'*' if text == "-1" => Data::Line(text.to_owned()),
        b'*' | b'~' | b'>' => items(b, count()?)?,
        b'%' | b'|' => items(b, count()?.checked_mul(2)?)?,
        b'$' | b'!' | b'=' => {
            let bytes = b.take(count()?)?.to_vec();
            (b.take(2)? == b"\r\n").then_some(Data::Blob(bytes))?
        }
        _ => return None,
    };
    Some(Resp { kind: *kind, data })
}
