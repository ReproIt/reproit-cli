//! MySQL reply packets with synthetic values. Each packet keeps its number and its type, and a row
//! keeps its protocol (text or binary) and its NULLs.

use anyhow::{Context, Result};
use reproit_proxy::{Packet, encode_packet, mysql_packet};

use super::pg::{Source, plain_text};
use super::scrubber::Scrubber;
use crate::show::bytes::{Bytes, Column};
use crate::show::mysql::{
    DECIMALS, FLOATS, Field, INTEGERS, TIMES, binary_row, field, is_eof, lenenc, lenenc_bytes,
};

const SESSION_CHANGED: u16 = 0x4000;
const DEPRECATED_EOF_LEN: usize = 5;
/// The types of a binary cell with a fixed length.
const FIXED: [(u8, usize); 8] =
    [(0x01, 1), (0x02, 2), (0x0D, 2), (0x03, 4), (0x09, 4), (0x08, 8), (0x04, 4), (0x05, 8)];

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    put_number(out, bytes.len() as u64);
    out.extend(bytes);
}

fn put_number(out: &mut Vec<u8>, n: u64) {
    let bytes = n.to_le_bytes();
    match n {
        0..=0xFA => out.push(bytes[0]),
        0xFB..=0xFFFF => out.extend([&[0xFC], &bytes[..2]].concat()),
        0x1_0000..=0xFF_FFFF => out.extend([&[0xFD], &bytes[..3]].concat()),
        _ => out.extend([&[0xFE], &bytes[..]].concat()),
    }
}

/// # Errors
/// The reply holds bytes that cannot be read, so they cannot be made safe.
pub fn reply(s: &mut Scrubber, mut wire: &[u8], source: &Source, execute: bool) -> Result<Vec<u8>> {
    let bad = "the MySQL reply cannot be read";
    let mut packets = Vec::new();
    while !wire.is_empty() {
        let (packet, used) = mysql_packet(wire).ok().flatten().context(bad)?;
        packets.push(packet);
        wire = &wire[used..];
    }
    let mut out = Vec::new();
    if source.sql.is_empty() {
        for packet in &packets {
            out.extend(encode_packet(packet.seq, &greeting(&packet.payload).context(bad)?));
        }
        return Ok(out);
    }
    if !execute {
        for (at, Packet { seq, payload }) in packets.iter().enumerate() {
            let new = match payload.first() {
                Some(0xFF) => error(s, payload),
                Some(0) if at == 0 => Some(payload.clone()),
                _ if is_eof(payload) => Some(payload.clone()),
                _ => definition(s, source, payload),
            };
            out.extend(encode_packet(*seq, &new.context(bad)?));
        }
        return Ok(out);
    }
    let mut rest = packets.as_slice();
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        let payload = &first.payload;
        let new = match payload.first() {
            Some(0xFF) => error(s, payload),
            Some(0) => ok(payload),
            Some(0xFB) => None,
            _ => {
                out.extend(encode_packet(first.seq, payload));
                let count = lenenc(&mut Bytes(payload)).and_then(|n| usize::try_from(n).ok());
                let count = count.filter(|n| *n <= rest.len()).context(bad)?;
                rest = rows(s, source, rest.split_at(count), &mut out)?;
                continue;
            }
        };
        out.extend(encode_packet(first.seq, &new.context(bad)?));
    }
    Ok(out)
}

/// Writes the column definitions, the rows, and the end of one result. Returns the packets after.
fn rows<'a>(
    s: &mut Scrubber,
    source: &Source,
    (columns, mut rest): (&[Packet], &'a [Packet]),
    out: &mut Vec<u8>,
) -> Result<&'a [Packet]> {
    let bad = "a MySQL result cannot be read";
    let mut fields = Vec::new();
    for Packet { seq, payload } in columns {
        fields.push(field(payload).context(bad)?);
        out.extend(encode_packet(*seq, &definition(s, source, payload).context(bad)?));
    }
    if let [Packet { seq, payload }, more @ ..] = rest
        && is_eof(payload)
        && payload.len() == DEPRECATED_EOF_LEN
        && !more.is_empty()
    {
        out.extend(encode_packet(*seq, payload));
        rest = more;
    }
    let end = rest.iter().position(|p| is_eof(&p.payload) || p.payload.first() == Some(&0xFF));
    let (data, after) = rest.split_at(end.context(bad)?);
    let names: Vec<Column> = fields.iter().map(|f| f.column.clone()).collect();
    let mut private = source.private(&names, false, s);
    for (private, field) in private.iter_mut().zip(&fields) {
        *private |= s.is_private(&field.column.origin);
    }
    let binary = data.iter().all(|p| binary_row(&fields, &p.payload).is_some());
    for Packet { seq, payload } in data {
        let new = if binary {
            row_binary(s, source, &fields, &private, payload)?
        } else {
            row_text(s, source, &fields, &private, payload)?
        };
        out.extend(encode_packet(*seq, &new));
    }
    let (last, after) = after.split_first().context(bad)?;
    let new = match last.payload.as_slice() {
        [0xFF, ..] => error(s, &last.payload),
        eof if eof.len() == DEPRECATED_EOF_LEN => Some(eof.to_vec()),
        _ => ok(&last.payload),
    };
    out.extend(encode_packet(last.seq, &new.context(bad)?));
    Ok(after)
}

/// A column definition: catalog, schema, table, real table, name, real name, then fixed bytes.
fn definition(s: &mut Scrubber, source: &Source, payload: &[u8]) -> Option<Vec<u8>> {
    let (mut b, mut out) = (Bytes(payload), Vec::new());
    for at in 0..6 {
        let text = std::str::from_utf8(lenenc_bytes(&mut b)?).ok()?;
        let new = match at {
            0 => text.to_owned(),
            1 if text.is_empty() => String::new(),
            1 => "db".to_owned(),
            _ if text == "?" || text.is_empty() => text.to_owned(),
            _ => source.column(s, text),
        };
        put(&mut out, new.as_bytes());
    }
    out.extend(b.0);
    Some(out)
}

/// An OK packet without the state of the session, which can name the database.
fn ok(payload: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bytes(payload.get(1..)?);
    let (affected, id) = (lenenc(&mut b)?, lenenc(&mut b)?);
    let (status, warnings) = (b.le_u16()?, b.le_u16()?);
    let mut out = vec![payload[0]];
    put_number(&mut out, affected);
    put_number(&mut out, id);
    out.extend((status & !SESSION_CHANGED).to_le_bytes());
    out.extend(warnings.to_le_bytes());
    // `Rows matched: 1  Changed: 1  Warnings: 0`, which drivers parse.
    let info = lenenc_bytes(&mut Bytes(b.0)).unwrap_or(b.0);
    let info = std::str::from_utf8(info).unwrap_or_default();
    let known = ["Rows matched: ", "Records: "].iter().any(|start| info.starts_with(start));
    let counts = info.split_whitespace().all(|word| {
        word.bytes().all(|b| b.is_ascii_digit())
            || matches!(
                word,
                "Rows" | "matched:" | "Changed:" | "Warnings:" | "Records:" | "Duplicates:"
            )
    });
    if known && counts {
        // The length before the text depends on the client, so a text that ends the packet stays.
        if b.0.ends_with(info.as_bytes()) {
            out.extend(b.0);
        } else {
            put(&mut out, info.as_bytes());
        }
    }
    Some(out)
}

fn error(s: &mut Scrubber, payload: &[u8]) -> Option<Vec<u8>> {
    let state = if payload.get(3) == Some(&b'#') { 9 } else { 3 };
    let (head, message) = payload.split_at_checked(state)?;
    let text = String::from_utf8_lossy(message);
    Some([head, s.opaque(&text).as_bytes()].concat())
}

/// The version of the server in a greeting can name its build or its owner.
fn greeting(payload: &[u8]) -> Option<Vec<u8>> {
    let end = payload.iter().position(|b| *b == 0)?;
    let version = std::str::from_utf8(payload.get(1..end)?).ok()?;
    let number = version.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(version.len());
    let maria = if version.contains("MariaDB") { "-MariaDB" } else { "" };
    let head = [&payload[..1], &version.as_bytes()[..number], maria.as_bytes()].concat();
    Some([&head, &payload[end..]].concat())
}

fn is_number(field: &Field) -> bool {
    [DECIMALS, INTEGERS, FLOATS].iter().any(|kinds| kinds.contains(&field.kind))
}

fn cell(s: &mut Scrubber, source: &Source, field: &Field, private: bool, cell: &[u8]) -> Vec<u8> {
    let name = &field.column.name;
    let kept = s.keeps_column(name) || s.keeps_column(&field.column.origin);
    let Some(text) = plain_text(cell) else {
        // A `BLOB`. A placeholder has the same type, because a blob is any bytes.
        return s.opaque(&format!("{cell:02x?}")).into_bytes();
    };
    if kept {
        s.keep_value(name, text);
        return cell.to_vec();
    }
    let new = if is_number(field) {
        s.number(text, private, true).unwrap_or_else(|| text.to_owned())
    } else if TIMES.contains(&field.kind) {
        let date = private && text.len() >= 10;
        if date { format!("2000-01-01{}", &text[10..]) } else { text.to_owned() }
    } else if source.catalog {
        s.catalog_cell(text)
    } else {
        s.value(name, text, private)
    };
    new.into_bytes()
}

fn row_text(
    s: &mut Scrubber,
    source: &Source,
    fields: &[Field],
    private: &[bool],
    payload: &[u8],
) -> Result<Vec<u8>> {
    let (mut b, mut out) = (Bytes(payload), Vec::new());
    for (field, private) in fields.iter().zip(private) {
        if b.0.first() == Some(&0xFB) {
            out.extend(b.take(1).unwrap_or_default());
            continue;
        }
        let old = lenenc_bytes(&mut b).context("a MySQL row cannot be read")?;
        put(&mut out, &cell(s, source, field, *private, old));
    }
    anyhow::ensure!(b.0.is_empty(), "a MySQL row cannot be read");
    Ok(out)
}

fn row_binary(
    s: &mut Scrubber,
    source: &Source,
    fields: &[Field],
    private: &[bool],
    payload: &[u8],
) -> Result<Vec<u8>> {
    let bad = "a MySQL row cannot be read";
    let mut b = Bytes(payload);
    let mut out = b.take(1 + (fields.len() + 9) / 8).context(bad)?.to_vec();
    for (at, (field, private)) in fields.iter().zip(private).enumerate() {
        if payload[1 + (at + 2) / 8] & (1 << ((at + 2) % 8)) != 0 {
            continue;
        }
        if let Some((_, len)) = FIXED.iter().find(|(kind, _)| *kind == field.kind) {
            let old = b.take(*len).context(bad)?;
            out.extend(fixed(s, field, *private, old));
        } else if TIMES.contains(&field.kind) {
            let len = b.u8().context(bad)?;
            let old = b.take(len.into()).context(bad)?;
            let hide = *private && !s.keeps_column(&field.column.name);
            // No bytes is the zero date, and 4 bytes are a date.
            if hide && len >= 4 && field.kind != 0x0B {
                out.extend([4, 0xD0, 0x07, 1, 1]);
            } else {
                out.push(len);
                out.extend(old);
            }
        } else {
            let old = lenenc_bytes(&mut b).context(bad)?;
            put(&mut out, &cell(s, source, field, *private, old));
        }
    }
    Ok(out)
}

/// A binary number of 1 to 8 bytes. A fake one has as many digits, so it fits the same bytes.
fn fixed(s: &mut Scrubber, field: &Field, private: bool, old: &[u8]) -> Vec<u8> {
    let kept = s.keeps_column(&field.column.name);
    if FLOATS.contains(&field.kind) {
        let one =
            if old.len() == 4 { 1f32.to_le_bytes().to_vec() } else { 1f64.to_le_bytes().to_vec() };
        return if private && !kept { one } else { old.to_vec() };
    }
    let mut wide = [0; 8];
    wide[..old.len()].copy_from_slice(old);
    let text = u64::from_le_bytes(wide).to_string();
    if kept {
        s.keep_value(&field.column.name, &text);
        return old.to_vec();
    }
    let new = s.number(&text, private, true).and_then(|new| new.parse::<u64>().ok());
    // A negative number reads as a very large one here, and stays unless it is private.
    new.map_or_else(|| old.to_vec(), |new| new.to_le_bytes()[..old.len()].to_vec())
}
