//! Rows, counts, and errors from recorded SQL Server reply tokens, and typed parameters.

use reproit_record::MssqlParam;
use serde_json::Value;

use super::bytes::{Bytes, clock, date, decimal, float, readable, uuid};
use super::{Column, DbError, Decoded, ResultSet};

const PLP: u16 = 0xFFFF;
const PLP_NULL: u64 = u64::MAX;
const DONE_COUNT: u16 = 0x10;
const NO_METADATA: u16 = 0xFFFF;

/// The type of a column or a parameter.
#[derive(Clone, Copy, Debug)]
struct Kind {
    id: u8,
    /// The fraction digits of a decimal or a time.
    scale: u8,
    /// The most bytes of a string type. `PLP` sends the value in chunks.
    max: u16,
}

/// `encrypted` is true when the login acknowledged column encryption, which adds a key table
/// count to each `COLMETADATA`.
#[must_use]
pub fn decode(wire: &[u8], encrypted: bool) -> Option<Decoded> {
    let (mut b, mut out) = (Bytes(wire), Decoded::default());
    let (mut kinds, mut open): (Vec<Kind>, Option<ResultSet>) = (Vec::new(), None);
    while let Some(token) = b.u8() {
        match token {
            0x81 => {
                let (columns, found) = metadata(&mut b, encrypted)?;
                kinds = found;
                out.results.extend(open.take());
                open = (!columns.is_empty())
                    .then(|| ResultSet { columns: Some(columns), ..ResultSet::default() });
            }
            0xD1 => {
                let row = kinds.iter().map(|k| value(*k, &mut b)).collect::<Option<_>>()?;
                open.as_mut()?.rows.push(row);
            }
            0xD2 => {
                let nulls = b.take(kinds.len().div_ceil(8))?;
                let cell = |(i, kind): (usize, &Kind)| match nulls[i / 8] & (1 << (i % 8)) {
                    0 => value(*kind, &mut b),
                    _ => Some(Value::Null),
                };
                let row = kinds.iter().enumerate().map(cell).collect::<Option<_>>()?;
                open.as_mut()?.rows.push(row);
            }
            0xFD..=0xFF => {
                let (status, _command) = (b.le_u16()?, b.le_u16()?);
                let count = u64::from_le_bytes(b.array()?);
                match open.take() {
                    Some(set) => out.results.push(set),
                    None if status & DONE_COUNT != 0 => out
                        .results
                        .push(ResultSet { affected_rows: Some(count), ..ResultSet::default() }),
                    None => {}
                }
            }
            0xAA => {
                let len = usize::from(b.le_u16()?);
                out.error = Some(error(b.take(len)?)?);
            }
            0x79 => {
                b.take(4)?;
            }
            0xAC => {
                b.take(2)?;
                name(&mut b)?;
                b.take(7)?;
                let kind = kind(&mut b)?;
                value(kind, &mut b)?;
            }
            0xA4 | 0xA5 | 0xA9 | 0xAB | 0xE3 => {
                let len = usize::from(b.le_u16()?);
                b.take(len)?;
            }
            _ => return None,
        }
    }
    out.results.extend(open);
    Some(out)
}

/// The value of an RPC parameter. Its type information starts with the status flags.
#[must_use]
pub fn param(param: &MssqlParam) -> Value {
    let Some(body) = &param.value else { return Value::Null };
    if let Some(text) = body.as_text().filter(|_| is_wide(param)) {
        return text.into();
    }
    let (Ok(info), Ok(bytes)) = (param.type_info.to_bytes(), body.to_bytes()) else {
        return Value::Null;
    };
    let kind = info.get(1..).and_then(|info| kind(&mut Bytes(info)));
    kind.and_then(|kind| cell(kind, &bytes)).unwrap_or_else(|| readable(&bytes))
}

/// `nchar` and `nvarchar`, whose values a capture holds as text.
#[must_use]
pub fn is_wide(param: &MssqlParam) -> bool {
    let info = param.type_info.to_bytes().unwrap_or_default();
    matches!(info.get(1), Some(0xE7 | 0xEF))
}

fn metadata(b: &mut Bytes, encrypted: bool) -> Option<(Vec<Column>, Vec<Kind>)> {
    let count = b.le_u16()?;
    if count == NO_METADATA {
        return Some((Vec::new(), Vec::new()));
    }
    if encrypted && b.le_u16()? != 0 {
        return None;
    }
    let column = |_| {
        b.take(6)?;
        let kind = kind(b)?;
        if matches!(kind.id, 0x22 | 0x23 | 0x63) {
            // The name of the table that a text pointer belongs to.
            for _ in 0..b.u8()? {
                let units = usize::from(b.le_u16()?);
                b.take(units * 2)?;
            }
        }
        let text = matches!(kind.id, 0x22..=0x24 | 0x62 | 0x63 | 0xA5..=0xFF);
        Some((Column { name: name(b)?, origin: String::new(), text }, kind))
    };
    (0..count).map(column).collect::<Option<Vec<_>>>().map(|all| all.into_iter().unzip())
}

fn name(b: &mut Bytes) -> Option<String> {
    let units = usize::from(b.u8()?);
    Some(utf16(b.take(units * 2)?))
}

#[must_use]
pub fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// A GUID in the other byte order: on the wire its first three groups are little-endian.
#[must_use]
pub fn swap_guid(mut guid: [u8; 16]) -> [u8; 16] {
    guid[..4].reverse();
    guid[4..6].reverse();
    guid[6..8].reverse();
    guid
}

#[must_use]
pub fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&units)
}

fn kind(b: &mut Bytes) -> Option<Kind> {
    let (id, mut scale, mut max) = (b.u8()?, 0, 0);
    match id {
        0x1F | 0x28 | 0x30 | 0x32 | 0x34 | 0x38 | 0x3A..=0x3E | 0x7A | 0x7F => {}
        0x24 | 0x26 | 0x68 | 0x6D..=0x6F => {
            b.u8()?;
        }
        0x29..=0x2B => scale = b.u8()?,
        0x6A | 0x6C => scale = b.array::<3>()?[2],
        0xA5 | 0xAD => max = b.le_u16()?,
        0xA7 | 0xAF | 0xE7 | 0xEF => {
            max = b.le_u16()?;
            b.take(5)?;
        }
        0x22 | 0x62 => {
            b.take(4)?;
        }
        0x23 | 0x63 => {
            b.take(9)?;
        }
        0xF1 => {
            max = PLP;
            if b.u8()? != 0 {
                name(b)?;
                name(b)?;
                let units = usize::from(b.le_u16()?);
                b.take(units * 2)?;
            }
        }
        _ => return None,
    }
    Some(Kind { id, scale, max })
}

/// Reads one value with the length prefix of its type. The outer `None` is a decode error.
fn value(kind: Kind, b: &mut Bytes) -> Option<Value> {
    let len = match kind.id {
        0x1F => return Some(Value::Null),
        0x30 | 0x32 => 1,
        0x34 => 2,
        0x38 | 0x3A | 0x3B | 0x7A => 4,
        0x3C..=0x3E | 0x7F => 8,
        0xA5..=0xFF if kind.max == PLP => {
            return chunks(kind, b);
        }
        0xA5..=0xFF => match b.le_u16()? {
            PLP => return Some(Value::Null),
            len => usize::from(len),
        },
        0x22 | 0x23 | 0x63 => match usize::from(b.u8()?) {
            0 => return Some(Value::Null),
            pointer => {
                b.take(pointer + 8)?;
                usize::try_from(b.le_u32()?).ok()?
            }
        },
        0x62 => match usize::try_from(b.le_u32()?).ok()? {
            0 => return Some(Value::Null),
            len => len,
        },
        _ => match usize::from(b.u8()?) {
            0 => return Some(Value::Null),
            len => len,
        },
    };
    cell(kind, b.take(len)?)
}

fn chunks(kind: Kind, b: &mut Bytes) -> Option<Value> {
    if u64::from_le_bytes(b.array()?) == PLP_NULL {
        return Some(Value::Null);
    }
    let mut out = Vec::new();
    loop {
        match usize::try_from(b.le_u32()?).ok()? {
            0 => return cell(kind, &out),
            len => out.extend_from_slice(b.take(len)?),
        }
    }
}

fn cell(kind: Kind, bytes: &[u8]) -> Option<Value> {
    let mut b = Bytes(bytes);
    Some(match (kind.id, bytes.len()) {
        (0x32 | 0x68, _) => (b.u8()? != 0).into(),
        (0x30 | 0x26, 1) => b.u8()?.into(),
        (0x34 | 0x26, 2) => i16::from_le_bytes(b.array()?).into(),
        (0x38 | 0x26, 4) => i32::from_le_bytes(b.array()?).into(),
        (0x7F | 0x26, 8) => i64::from_le_bytes(b.array()?).into(),
        (0x3B | 0x6D, 4) => float(f64::from(f32::from_le_bytes(b.array()?))),
        (0x3E | 0x6D, 8) => float(f64::from_le_bytes(b.array()?)),
        (0x7A | 0x6E, 4) => money(i64::from(i32::from_le_bytes(b.array()?))).into(),
        (0x3C | 0x6E, 8) => {
            let (high, low) = (i32::from_le_bytes(b.array()?), b.le_u32()?);
            money((i64::from(high) << 32) | i64::from(low)).into()
        }
        (0x3A | 0x6F, 4) => {
            let (days, minutes) = (b.le_u16()?, b.le_u16()?);
            let time = clock(u64::from(minutes) * 60_000_000);
            format!("{} {time}", date(1900, i64::from(days))?).into()
        }
        (0x3D | 0x6F, 8) => {
            let (days, ticks) = (i32::from_le_bytes(b.array()?), b.le_u32()?);
            // A tick is 1/300 s, which the server shows in milliseconds.
            let millis = (u64::from(ticks) * 10 + 1) / 3;
            format!("{} {}", date(1900, i64::from(days))?, clock(millis * 1000)).into()
        }
        (0x24, 16) => uuid(&swap_guid(bytes.try_into().ok()?))?.into(),
        (0x6A | 0x6C, 2..=17) => {
            let (sign, mut wide) = (b.u8()?, [0u8; 16]);
            wide[..b.0.len()].copy_from_slice(b.0);
            decimal(sign == 0, u128::from_le_bytes(wide), usize::from(kind.scale)).into()
        }
        (0x28, 3) => days(&mut b)?.into(),
        (0x29, 3..=5) => ticks(&mut b, bytes.len(), kind.scale)?.into(),
        (0x2A, 6..=8) => {
            let time = ticks(&mut b, bytes.len() - 3, kind.scale)?;
            format!("{} {time}", days(&mut b)?).into()
        }
        (0x2B, 8..=10) => {
            let time = ticks(&mut b, bytes.len() - 5, kind.scale)?;
            // The stored time is UTC. The offset only says how the server prints it.
            format!("{} {time}+00", days(&mut b)?).into()
        }
        (0xE7 | 0xEF | 0x63 | 0xF1, _) => utf16(bytes).into(),
        (0xA7 | 0xAF | 0x23, _) => match std::str::from_utf8(bytes) {
            Ok(text) => text.into(),
            Err(_) => bytes.iter().map(|b| char::from(*b)).collect::<String>().into(),
        },
        _ => readable(bytes),
    })
}

fn money(units: i64) -> String {
    decimal(units < 0, u128::from(units.unsigned_abs()), 4)
}

fn days(b: &mut Bytes) -> Option<String> {
    let [x, y, z] = b.array()?;
    date(1, i64::from(u32::from_le_bytes([x, y, z, 0])))
}

/// A time of `len` bytes in units of 10^-scale seconds, shown in microseconds.
fn ticks(b: &mut Bytes, len: usize, scale: u8) -> Option<String> {
    let mut wide = [0u8; 8];
    wide.get_mut(..len)?.copy_from_slice(b.take(len)?);
    let count = u64::from_le_bytes(wide);
    let micros = match scale {
        0..=6 => count.checked_mul(10u64.pow(6 - u32::from(scale)))?,
        7 => count / 10,
        _ => return None,
    };
    Some(clock(micros))
}

fn error(body: &[u8]) -> Option<DbError> {
    let mut b = Bytes(body);
    let code = b.le_u32()?.to_string();
    b.take(2)?;
    let units = usize::from(b.le_u16()?);
    Some(DbError { code, message: utf16(b.take(units * 2)?), detail: None })
}
