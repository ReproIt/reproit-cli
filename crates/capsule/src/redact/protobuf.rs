//! The strings of gRPC and protobuf messages. Redaction cannot read their field names, so it
//! cannot know which string is a secret. The bytes stay exact. No error message, assert reason,
//! or printed app line repeats one of these strings, also one of a compressed gRPC frame.

use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reproit_record::{Body, Capture};

use super::compressed::{Decoded, MAX_CAPTURE_DECODED_BYTES, decode, messages};
use super::spread::MIN_SPREAD;

const MAX_STRINGS: usize = 10_000;
const MAX_DEPTH: usize = 16;

/// The strings of a capture, and whether a message could not be read.
#[derive(Default)]
pub(super) struct Strings {
    pub(super) found: BTreeSet<String>,
    pub(super) unreadable: bool,
    budget: usize,
}

/// How a body holds its messages.
enum Kind {
    Bare,
    Frames { base64: bool },
}

fn kind(headers: &[(String, String)]) -> Option<Kind> {
    let mime = header(headers, "content-type")?.split(';').next().unwrap_or_default().trim();
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("application/grpc-web-text") {
        return Some(Kind::Frames { base64: true });
    }
    // A `+json` message has field names, and it is framed too.
    if mime.starts_with("application/grpc") || mime.starts_with("application/connect+") {
        return Some(Kind::Frames { base64: false });
    }
    let bare = ["application/proto", "application/protobuf", "application/x-protobuf"];
    let bare = bare.contains(&mime.as_str())
        || mime == "application/vnd.google.protobuf"
        || mime.ends_with("+proto");
    bare.then_some(Kind::Bare)
}

fn header<'a>(headers: &'a [(String, String)], wanted: &str) -> Option<&'a str> {
    let found = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(wanted));
    found.map(|(_, value)| value.as_str())
}

/// True when `capture` has a gRPC or protobuf message.
pub(super) fn has_messages(capture: &Capture) -> bool {
    messages(capture).iter().any(|(headers, body)| !body.is_empty() && kind(headers).is_some())
}

pub(super) fn strings(capture: &Capture) -> Strings {
    let mut all = Strings { budget: MAX_CAPTURE_DECODED_BYTES, ..Strings::default() };
    for (headers, body) in messages(capture) {
        let Some(kind) = kind(headers) else { continue };
        if all.body(headers, body, &kind).is_none() {
            all.unreadable = true;
        }
    }
    all.unreadable |= all.found.len() >= MAX_STRINGS;
    all
}

impl Strings {
    /// `None` when a message of the body cannot be read.
    fn body(&mut self, headers: &[(String, String)], body: &Body, kind: &Kind) -> Option<()> {
        // A whole body under `content-encoding`. The general rule reports one that is broken.
        let plain = match decode(headers, body, &mut self.budget) {
            Decoded::Bytes(bytes) => bytes,
            Decoded::Plain => body.to_bytes().ok()?,
            Decoded::Unreadable => return None,
        };
        let Kind::Frames { base64 } = kind else {
            self.message(&plain, 0);
            return Some(());
        };
        let plain = if *base64 { from_base64(&plain)? } else { plain };
        let encoding = header(headers, "grpc-encoding")
            .or_else(|| header(headers, "connect-content-encoding"))
            .unwrap_or_default();
        let mut rest = plain.as_slice();
        while !rest.is_empty() {
            let (&flags, after) = rest.split_first()?;
            let (length, after) = after.split_first_chunk::<4>()?;
            let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
            let (frame, after) = after.split_at_checked(length)?;
            rest = after;
            if flags & 1 == 0 {
                self.message(frame, 0);
                continue;
            }
            let headers = [("content-encoding".to_owned(), encoding.to_owned())];
            match decode(&headers, &Body::B64(STANDARD.encode(frame)), &mut self.budget) {
                Decoded::Bytes(bytes) => self.message(&bytes, 0),
                Decoded::Plain if frame.is_empty() => {}
                Decoded::Plain | Decoded::Unreadable => return None,
            }
        }
        Some(())
    }

    /// Collects the strings of one message. A frame with JSON has them in its text.
    fn message(&mut self, bytes: &[u8], depth: usize) {
        if depth == 0
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes)
        {
            self.json(&value);
            return;
        }
        for field in fields(bytes).into_iter().flatten() {
            self.add(field);
            if depth < MAX_DEPTH {
                self.message(field, depth + 1);
            }
        }
    }

    fn json(&mut self, value: &serde_json::Value) {
        match value {
            serde_json::Value::String(text) => self.add(text.as_bytes()),
            serde_json::Value::Array(items) => items.iter().for_each(|item| self.json(item)),
            serde_json::Value::Object(map) => map.values().for_each(|item| self.json(item)),
            _ => {}
        }
    }

    fn add(&mut self, bytes: &[u8]) {
        let Ok(text) = std::str::from_utf8(bytes) else { return };
        let printed = |c: char| !c.is_control() || c.is_whitespace();
        if text.len() >= MIN_SPREAD && text.chars().all(printed) && self.found.len() < MAX_STRINGS {
            self.found.insert(text.to_owned());
        }
    }
}

/// The length-delimited fields of a message, or `None` when the bytes are no message.
fn fields(mut bytes: &[u8]) -> Option<Vec<&[u8]>> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        if tag >> 3 == 0 {
            return None;
        }
        let skip = match tag & 7 {
            0 => {
                varint(&mut bytes)?;
                0
            }
            1 => 8,
            2 => {
                let length = usize::try_from(varint(&mut bytes)?).ok()?;
                let (field, rest) = bytes.split_at_checked(length)?;
                found.push(field);
                bytes = rest;
                0
            }
            5 => 4,
            _ => return None,
        };
        bytes = bytes.get(skip..)?;
    }
    Some(found)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// grpc-web-text joins the base64 of each chunk, so padding can stand in the middle.
fn from_base64(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for group in text.chunks(4) {
        out.extend(STANDARD.decode(group).ok()?);
    }
    Some(out)
}
