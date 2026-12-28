//! Compressed HTTP bodies. Redaction and each output read them decoded, within strict limits, so
//! that a secret inside one is known. The stored bytes stay exact: the app gets them in replay.
//!
//! A secret of a compressed body leaves no sealed text in clear: the error, the assert reason, and
//! what a [`super::Hider`] masks. A body that cannot be decoded can hold any secret, so then the
//! error message and the reason are masked whole.

use std::io::Read;

use reproit_record::{Body, Call, Capture, Effect, Reply};

/// The most bytes that one body may decode to, also in one layer of stacked encodings.
const MAX_DECODED_BYTES: usize = 8 * 1024 * 1024;
/// The most bytes that all compressed bodies of one capture may decode to.
pub(super) const MAX_CAPTURE_DECODED_BYTES: usize = 32 * 1024 * 1024;
/// The most encodings on one body, such as `gzip, br`.
const MAX_LAYERS: usize = 4;

/// What stands for the free text of a capture whose secrets cannot all be known.
pub const UNREADABLE: &str = "[REDACTED] (a compressed body cannot be read, so its secrets are \
                              not known)";

/// A compressed body as a reader of its text sees it.
pub enum Decoded {
    /// Not compressed, or the client that recorded it decoded it already.
    Plain,
    Bytes(Vec<u8>),
    /// An unknown encoding, broken bytes, or more bytes than the limits allow.
    Unreadable,
}

#[derive(Clone, Copy)]
enum Encoding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b, 0x08];
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

/// The encodings in the order that the sender applied them. `None` for one that is not known.
fn declared(headers: &[(String, String)]) -> Vec<Option<Encoding>> {
    let of = |wanted: &'static str| {
        let named = headers.iter().filter(move |(name, _)| name.eq_ignore_ascii_case(wanted));
        named.flat_map(|(_, value)| value.split(','))
    };
    let all = of("content-encoding").chain(of("transfer-encoding"));
    let names = all.map(|name| name.trim().to_ascii_lowercase());
    names
        .filter(|name| !matches!(name.as_str(), "" | "identity" | "chunked"))
        .map(|name| match name.as_str() {
            "gzip" | "x-gzip" => Some(Encoding::Gzip),
            "deflate" => Some(Encoding::Deflate),
            "br" => Some(Encoding::Brotli),
            "zstd" => Some(Encoding::Zstd),
            _ => None,
        })
        .collect()
}

/// The encodings of `body`, also of a gzip or zstd body that no header declares.
fn layers(headers: &[(String, String)], body: &Body) -> Vec<Option<Encoding>> {
    let declared = declared(headers);
    let Body::B64(_) = body else { return declared };
    if !declared.is_empty() {
        return declared;
    }
    let bytes = body.to_bytes().unwrap_or_default();
    if bytes.starts_with(GZIP_MAGIC) {
        vec![Some(Encoding::Gzip)]
    } else if bytes.starts_with(ZSTD_MAGIC) {
        vec![Some(Encoding::Zstd)]
    } else {
        Vec::new()
    }
}

/// Decodes one body within the limits of a body.
#[must_use]
pub fn unpack(headers: &[(String, String)], body: &Body) -> Decoded {
    decode(headers, body, &mut { MAX_DECODED_BYTES })
}

/// True for a body that a reader cannot read as it is.
#[must_use]
pub fn is_compressed(headers: &[(String, String)], body: &Body) -> bool {
    matches!(body, Body::B64(_)) && !layers(headers, body).is_empty()
}

/// Decodes `body` within `budget`, the bytes that the capture may still decode to.
pub(super) fn decode(headers: &[(String, String)], body: &Body, budget: &mut usize) -> Decoded {
    let layers = layers(headers, body);
    if layers.is_empty() || body.is_empty() {
        return Decoded::Plain;
    }
    match decode_layers(&layers, body, (*budget).min(MAX_DECODED_BYTES)) {
        Some(bytes) => {
            *budget -= bytes.len();
            Decoded::Bytes(bytes)
        }
        // A compressed stream is not valid text, so text under an encoding header was decoded.
        None if matches!(body, Body::Text(_)) => Decoded::Plain,
        None => Decoded::Unreadable,
    }
}

fn decode_layers(layers: &[Option<Encoding>], body: &Body, limit: usize) -> Option<Vec<u8>> {
    if layers.len() > MAX_LAYERS {
        return None;
    }
    let mut bytes = body.to_bytes().ok()?;
    for layer in layers.iter().rev() {
        bytes = match (*layer)? {
            Encoding::Gzip => read(flate2::read::MultiGzDecoder::new(&bytes[..]), limit)?,
            // Most senders write the zlib form, and some write the bare stream.
            Encoding::Deflate => read(flate2::read::ZlibDecoder::new(&bytes[..]), limit)
                .or_else(|| read(flate2::read::DeflateDecoder::new(&bytes[..]), limit))?,
            Encoding::Brotli => {
                read(brotli_decompressor::Decompressor::new(&bytes[..], 4096), limit)?
            }
            Encoding::Zstd => zstd(&bytes, limit)?,
        };
    }
    Some(bytes)
}

/// All bytes of `reader`, or `None` when it fails or gives more than `limit`.
fn read(reader: impl Read, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() <= limit).then_some(out)
}

/// Each frame of a zstd body.
fn zstd(mut bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let frame = ruzstd::decoding::StreamingDecoder::new(&mut bytes).ok()?;
        out.extend(read(frame, limit - out.len())?);
    }
    Some(out)
}

/// Each HTTP message and broker publish of `capture`: its headers and its body.
pub(super) fn messages(capture: &Capture) -> Vec<(&[(String, String)], &Body)> {
    let (headers, body) = capture.inbound();
    let mut all: Vec<(&[(String, String)], &Body)> = vec![(headers, body)];
    let response = capture.outcome.response.iter();
    all.extend(response.map(|r| (r.headers.as_slice(), &r.body)));
    let effects = capture.effects.iter().chain(&capture.boot).chain(&capture.support);
    effects.for_each(|effect| messages_of(effect, &mut all));
    all
}

fn messages_of<'a>(effect: &'a Effect, all: &mut Vec<(&'a [(String, String)], &'a Body)>) {
    match &effect.call {
        Call::Http { headers, body, .. } | Call::Amqp { headers, body, .. } => {
            all.push((headers, body));
        }
        Call::Nats { headers, payload, .. } => all.push((headers, payload)),
        Call::Kafka { records } => {
            all.extend(records.iter().filter_map(|r| Some((&r.headers[..], r.value.as_ref()?))));
        }
        _ => {}
    }
    if let Reply::Http { headers, body, .. } = &effect.reply {
        all.push((headers, body));
    }
}

/// True when a body of `capture` needs decoding before a reader can see its secrets.
#[must_use]
pub fn has_compressed(capture: &Capture) -> bool {
    messages(capture).iter().any(|(headers, body)| is_compressed(headers, body))
}

/// True when a compressed body of `capture` cannot be read, so not all its secrets are known.
#[must_use]
pub fn has_unreadable(capture: &Capture) -> bool {
    let mut budget = MAX_CAPTURE_DECODED_BYTES;
    let mut all = messages(capture).into_iter();
    all.any(|(headers, body)| matches!(decode(headers, body, &mut budget), Decoded::Unreadable))
}
