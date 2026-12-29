//! Edits of the strings and numbers in a BSON document. Each length on the way to an edited value is
//! computed again. A document that is not valid stays as it is.

use super::bytes::Bytes;
use super::json::Scalar;

/// MongoDB refuses documents nested deeper than this.
const MAX_DEPTH: usize = 100;

/// The bytes after the name of an element, by its type, for the types of a fixed size.
fn fixed_len(kind: u8) -> Option<usize> {
    Some(match kind {
        0x06 | 0x0A | 0x7F | 0xFF => 0,
        0x08 => 1,
        0x07 => 12,
        0x09 | 0x11 => 8,
        0x13 => 16,
        _ => return None,
    })
}

/// The bytes of a string with a length prefix, without its end byte.
fn string<'a>(b: &mut Bytes<'a>) -> Option<&'a [u8]> {
    let len = usize::try_from(b.le_i32()?).ok()?;
    let (end, text) = b.take(len)?.split_last()?;
    (*end == 0).then_some(text)
}

/// The bytes of a document that start with its own length.
fn embedded<'a>(b: &mut Bytes<'a>) -> Option<&'a [u8]> {
    let len = i32::from_le_bytes(*b.0.first_chunk()?);
    b.take(usize::try_from(len).ok()?)
}

/// Runs `edit` on each string and number of the document in `bytes`, with the name of its field. An
/// item of an array has the name of the array. `Some` replaces the value with a string.
pub fn edit_bson(
    bytes: &[u8],
    edit: &mut impl FnMut(&str, Scalar) -> Option<String>,
) -> Option<Vec<u8>> {
    document(bytes, None, 0, edit)
}

fn document(
    bytes: &[u8],
    list: Option<&str>,
    depth: usize,
    edit: &mut impl FnMut(&str, Scalar) -> Option<String>,
) -> Option<Vec<u8>> {
    let len = usize::try_from(i32::from_le_bytes(*bytes.first_chunk()?)).ok()?;
    let (end, body) = bytes.get(4..)?.split_last()?;
    if depth > MAX_DEPTH || len != bytes.len() || *end != 0 {
        return None;
    }
    let (mut from, mut out) = (Bytes(body), vec![0; 4]);
    while let Some((&kind, rest)) = from.0.split_first() {
        from.0 = rest;
        let raw_name = from.until_nul()?;
        let own = std::str::from_utf8(raw_name).ok()?;
        let name = list.unwrap_or(own);
        let before = from.0;
        let (changed, value) = match kind {
            0x02 => (edit(name, Scalar::Text(std::str::from_utf8(string(&mut from)?).ok()?)), None),
            0x01 | 0x10 | 0x12 => (edit(name, Scalar::Number(&number(kind, &mut from)?)), None),
            0x03 | 0x04 => {
                let list = (kind == 0x04).then_some(name);
                (None, Some(document(embedded(&mut from)?, list, depth + 1, edit)?))
            }
            _ => {
                skip(kind, &mut from)?;
                (None, None)
            }
        };
        out.push(if changed.is_some() { 0x02 } else { kind });
        out.extend_from_slice(raw_name);
        out.push(0);
        if let Some(text) = changed {
            out.extend(i32::try_from(text.len() + 1).ok()?.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
            out.push(0);
        } else {
            let same = &before[..before.len() - from.0.len()];
            out.extend_from_slice(value.as_deref().unwrap_or(same));
        }
    }
    out.push(0);
    let len = i32::try_from(out.len()).ok()?;
    out[..4].copy_from_slice(&len.to_le_bytes());
    Some(out)
}

fn number(kind: u8, from: &mut Bytes) -> Option<String> {
    Some(match kind {
        0x01 => f64::from_le_bytes(from.array()?).to_string(),
        0x10 => from.le_i32()?.to_string(),
        _ => i64::from_le_bytes(from.array()?).to_string(),
    })
}

fn skip(kind: u8, from: &mut Bytes) -> Option<()> {
    match kind {
        0x05 => {
            let len = usize::try_from(from.le_i32()?).ok()?;
            from.take(len.checked_add(1)?)?;
        }
        0x0B => {
            from.until_nul()?;
            from.until_nul()?;
        }
        0x0C => {
            string(from)?;
            from.take(12)?;
        }
        0x0D | 0x0E => drop(string(from)?),
        0x0F => drop(embedded(from)?),
        _ => drop(from.take(fixed_len(kind)?)?),
    }
    Some(())
}
