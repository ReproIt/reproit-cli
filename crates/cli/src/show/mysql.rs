//! Rows, counts, and errors from recorded `MySQL` reply bytes.

use reproit_proxy::mysql_packet;
use serde_json::Value;

use super::bytes::{
    Bytes, Column, DbError, Decoded, ResultSet, float, json_or_text, number, readable,
};

const MORE_RESULTS: u16 = 0x0008;
const UNSIGNED: u16 = 0x0020;
pub const JSON: u8 = 0xF5;
pub const DECIMALS: &[u8] = &[0x00, 0xF6];
pub const INTEGERS: &[u8] = &[0x01, 0x02, 0x03, 0x08, 0x09, 0x0D];
pub const FLOATS: &[u8] = &[0x04, 0x05];
pub const TIMES: &[u8] = &[0x07, 0x0A, 0x0B, 0x0C];

pub struct Field {
    pub column: Column,
    pub kind: u8,
    unsigned: bool,
}

pub fn decode(mut wire: &[u8]) -> Option<Decoded> {
    let mut packets = Vec::new();
    while !wire.is_empty() {
        let (packet, used) = mysql_packet(wire).ok()??;
        packets.push(packet.payload);
        wire = &wire[used..];
    }
    let (mut out, mut packets) = (Decoded::default(), packets.into_iter());
    loop {
        let first = packets.next()?;
        let more = match first.first()? {
            0xFF => {
                out.error = Some(error(&first)?);
                return Some(out);
            }
            0x00 => {
                let (affected, status) = ok_status(&first)?;
                out.results.push(ResultSet { affected_rows: Some(affected), ..Default::default() });
                status
            }
            _ => {
                let count = lenenc(&mut Bytes(&first))?;
                let fields: Vec<Field> =
                    (0..count).map(|_| field(&packets.next()?)).collect::<Option<_>>()?;
                let mut rows = Vec::new();
                let mut packet = packets.next()?;
                // The EOF after the definitions, which newer clients turn off.
                if is_eof(&packet) && !packets.as_slice().is_empty() && packet.len() == 5 {
                    packet = packets.next()?;
                }
                while !is_eof(&packet) {
                    if packet.first() == Some(&0xFF) {
                        out.error = Some(error(&packet)?);
                        break;
                    }
                    rows.push(packet);
                    packet = packets.next()?;
                }
                out.results.push(result(fields, &rows)?);
                if out.error.is_some() {
                    return Some(out);
                }
                // EOF has warnings then status. The OK packet that replaces it is longer.
                if packet.len() == 5 {
                    Bytes(&packet[3..]).le_u16()?
                } else {
                    ok_status(&packet)?.1
                }
            }
        };
        if more & MORE_RESULTS == 0 {
            return Some(out);
        }
    }
}

/// A row that starts with 0xFE would be 16 MiB or more, which the proxy never records.
pub fn is_eof(packet: &[u8]) -> bool {
    packet.first() == Some(&0xFE)
}

fn ok_status(packet: &[u8]) -> Option<(u64, u16)> {
    let mut b = Bytes(packet.get(1..)?);
    let affected = lenenc(&mut b)?;
    lenenc(&mut b)?;
    Some((affected, b.le_u16()?))
}

fn error(packet: &[u8]) -> Option<DbError> {
    let mut b = Bytes(packet.get(1..)?);
    let code = b.le_u16()?.to_string();
    if b.0.first() == Some(&b'#') {
        b.take(6)?;
    }
    let message = String::from_utf8_lossy(b.0).into_owned();
    Some(DbError { code, message, detail: None })
}

pub fn lenenc(b: &mut Bytes) -> Option<u64> {
    let wide = |b: &mut Bytes, size: usize| {
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(b.take(size)?);
        Some(u64::from_le_bytes(bytes))
    };
    match b.u8()? {
        n @ 0..=0xFA => Some(u64::from(n)),
        0xFC => wide(b, 2),
        0xFD => wide(b, 3),
        0xFE => wide(b, 8),
        _ => None,
    }
}

pub fn lenenc_bytes<'a>(b: &mut Bytes<'a>) -> Option<&'a [u8]> {
    let len = usize::try_from(lenenc(b)?).ok()?;
    b.take(len)
}

pub fn field(packet: &[u8]) -> Option<Field> {
    let mut b = Bytes(packet);
    let mut parts = [""; 6];
    for part in &mut parts {
        *part = std::str::from_utf8(lenenc_bytes(&mut b)?).ok()?;
    }
    b.take(7)?;
    let kind = b.u8()?;
    let unsigned = b.le_u16()? & UNSIGNED != 0;
    let text = ![DECIMALS, INTEGERS, FLOATS, TIMES].iter().any(|kinds| kinds.contains(&kind));
    let column = Column { name: parts[4].to_owned(), origin: parts[5].to_owned(), text };
    Some(Field { column, kind, unsigned })
}

/// The capture does not say which protocol the rows have. A binary row starts with 0x00, and all
/// of its bytes must fit the columns, which a text row with an empty first cell does not do.
fn result(fields: Vec<Field>, rows: &[Vec<u8>]) -> Option<ResultSet> {
    let all = |row: fn(&[Field], &[u8]) -> Option<Vec<Value>>| {
        rows.iter().map(|packet| row(&fields, packet)).collect::<Option<Vec<_>>>()
    };
    let rows = all(binary_row).or_else(|| all(text_row))?;
    let columns = Some(fields.into_iter().map(|f| f.column).collect());
    Some(ResultSet { columns, rows, ..ResultSet::default() })
}

fn text_row(fields: &[Field], packet: &[u8]) -> Option<Vec<Value>> {
    let mut b = Bytes(packet);
    let cell = |field: &Field| {
        if b.0.first() == Some(&0xFB) {
            return b.take(1).map(|_| Value::Null);
        }
        let bytes = lenenc_bytes(&mut b)?;
        let numeric = INTEGERS.contains(&field.kind) || FLOATS.contains(&field.kind);
        Some(match std::str::from_utf8(bytes) {
            Ok(text) if numeric => number(text),
            Ok(text) if field.kind == JSON => json_or_text(text),
            _ => readable(bytes),
        })
    };
    let row = fields.iter().map(cell).collect::<Option<_>>()?;
    b.0.is_empty().then_some(row)
}

pub fn binary_row(fields: &[Field], packet: &[u8]) -> Option<Vec<Value>> {
    let mut b = Bytes(packet);
    if b.u8()? != 0 {
        return None;
    }
    let nulls = b.take((fields.len() + 9) / 8)?;
    let cell = |(i, field): (usize, &Field)| {
        if nulls[(i + 2) / 8] & (1 << ((i + 2) % 8)) != 0 {
            return Some(Value::Null);
        }
        binary_cell(field, &mut b)
    };
    let row = fields.iter().enumerate().map(cell).collect::<Option<_>>()?;
    b.0.is_empty().then_some(row)
}

fn binary_cell(field: &Field, b: &mut Bytes) -> Option<Value> {
    Some(match (field.kind, field.unsigned) {
        (0x01, true) => b.u8()?.into(),
        (0x01, false) => i8::from_le_bytes(b.array()?).into(),
        (0x02 | 0x0D, true) => b.le_u16()?.into(),
        (0x02 | 0x0D, false) => i16::from_le_bytes(b.array()?).into(),
        (0x03 | 0x09, true) => b.le_u32()?.into(),
        (0x03 | 0x09, false) => i32::from_le_bytes(b.array()?).into(),
        (0x08, true) => u64::from_le_bytes(b.array()?).into(),
        (0x08, false) => i64::from_le_bytes(b.array()?).into(),
        (0x04, _) => float(f64::from(f32::from_le_bytes(b.array()?))),
        (0x05, _) => float(f64::from_le_bytes(b.array()?)),
        (kind, _) if TIMES.contains(&kind) => {
            let len = usize::from(b.u8()?);
            moment(kind, b.take(len)?)?.into()
        }
        (JSON, _) => json_or_text(std::str::from_utf8(lenenc_bytes(b)?).ok()?),
        _ => readable(lenenc_bytes(b)?),
    })
}

/// A binary date, datetime, or time. Zero parts at the end are left out on the wire.
fn moment(kind: u8, bytes: &[u8]) -> Option<String> {
    if kind == 0x0B {
        let mut full = [0u8; 12];
        full.get_mut(..bytes.len())?.copy_from_slice(bytes);
        let mut b = Bytes(&full);
        let (sign, days) = (if b.u8()? == 0 { "" } else { "-" }, b.le_u32()?);
        let (h, m, s) = (b.u8()?, b.u8()?, b.u8()?);
        let hours = u64::from(days) * 24 + u64::from(h);
        return Some(format!("{sign}{hours:02}:{m:02}:{s:02}{}", fraction(b.le_u32()?)));
    }
    let mut full = [0u8; 11];
    full.get_mut(..bytes.len())?.copy_from_slice(bytes);
    let mut b = Bytes(&full);
    let date = format!("{:04}-{:02}-{:02}", b.le_u16()?, b.u8()?, b.u8()?);
    if kind == 0x0A {
        return Some(date);
    }
    let (h, m, s) = (b.u8()?, b.u8()?, b.u8()?);
    Some(format!("{date} {h:02}:{m:02}:{s:02}{}", fraction(b.le_u32()?)))
}

fn fraction(micros: u32) -> String {
    if micros == 0 { String::new() } else { format!(".{micros:06}") }
}
