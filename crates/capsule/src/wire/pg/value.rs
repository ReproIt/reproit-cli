//! The JSON value of a Postgres cell, from its text or its binary form.

use reproit_record::timestamp_text;
use serde_json::Value;

use super::{ARRAYS, JSON, JSONB, NUMBERS, sized};
use crate::wire::bytes::{Bytes, clock, date, float, json_or_text, number, readable, uuid};

const MAX_ARRAY_ITEMS: usize = 10_000;

pub(super) fn is_array(oid: u32) -> bool {
    ARRAYS.iter().any(|(array, _)| *array == oid)
}

/// True when `cell` reads as the text form of its type. The binary forms of these types have a
/// fixed length that the text form does not have, or bytes that are no digits.
pub(super) fn fits_text(oid: u32, cell: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(cell) else { return false };
    match oid {
        16 => matches!(text, "t" | "f"),
        _ if NUMBERS.contains(&oid) => text.parse::<f64>().is_ok(),
        1082 | 1114 | 1184 => cell.len() > 8 || text.ends_with("infinity"),
        1083 => text.contains(':'),
        2950 => cell.len() == 36,
        JSONB => cell.first() != Some(&1),
        _ if is_array(oid) => text.starts_with(['{', '[']),
        _ => true,
    }
}

/// A whole row, or a type of an extension such as `hstore`: it holds fields whose names or
/// limits the reply does not give, so nothing can mask one of them.
pub(super) fn holds_fields(oid: u32, cell: &[u8]) -> bool {
    const RECORD: u32 = 2249;
    const RECORDS: u32 = 2287;
    const FIRST_USER_OID: u32 = 16_384;
    let starts = [&b"("[..], b"{\"(", b"{("].iter().any(|start| cell.starts_with(start));
    let binary = cell.contains(&0);
    matches!(oid, RECORD | RECORDS)
        || oid >= FIRST_USER_OID && (starts || binary || cell.windows(2).any(|w| w == b"=>"))
}

pub(super) fn from_text(oid: u32, cell: &[u8]) -> Value {
    let Ok(text) = std::str::from_utf8(cell) else { return readable(cell) };
    match oid {
        16 => (text == "t").into(),
        // JSON readers round a long `numeric`, so it stays text.
        1700 => text.into(),
        _ if NUMBERS.contains(&oid) => number(text),
        JSON | JSONB => json_or_text(text),
        _ => readable(cell),
    }
}

pub(super) fn from_binary(oid: u32, cell: &[u8]) -> Option<Value> {
    let mut b = Bytes(cell);
    Some(match oid {
        16 => (b.u8()? != 0).into(),
        20 => i64::from_be_bytes(b.array()?).into(),
        21 => i16::from_be_bytes(b.array()?).into(),
        23 => b.be_i32()?.into(),
        26 => u32::from_be_bytes(b.array()?).into(),
        700 => float(f64::from(f32::from_be_bytes(b.array()?))),
        701 => float(f64::from_be_bytes(b.array()?)),
        1082 => date(2000, i64::from(b.be_i32()?))?.into(),
        1083 => clock(u64::from_be_bytes(b.array()?)).into(),
        1114 => timestamp_text(i64::from_be_bytes(b.array()?))?.into(),
        1184 => (timestamp_text(i64::from_be_bytes(b.array()?))? + "+00").into(),
        1700 => numeric(&mut b)?.into(),
        2950 => uuid(cell)?.into(),
        JSON => json_or_text(std::str::from_utf8(cell).ok()?),
        JSONB => json_or_text(std::str::from_utf8(cell.get(1..)?).ok()?),
        _ if is_array(oid) => array(&mut b)?,
        _ => return None,
    })
}

const MAX_NUMERIC_WEIGHT: i16 = 64;
const MAX_NUMERIC_SCALE: usize = 256;

/// Base 10,000 digits: `weight` is the power of the first one, `scale` the shown fraction.
fn numeric(b: &mut Bytes) -> Option<String> {
    let (count, weight) = (b.be_u16()?, i16::from_be_bytes(b.array()?));
    let (sign, scale) = (b.be_u16()?, usize::from(b.be_u16()?));
    // A file can claim a number that is far longer than its bytes.
    if weight > MAX_NUMERIC_WEIGHT || scale > MAX_NUMERIC_SCALE {
        return None;
    }
    match sign {
        0 | 0x4000 => {}
        0xC000 => return Some("NaN".to_owned()),
        0xD000 => return Some("Infinity".to_owned()),
        0xF000 => return Some("-Infinity".to_owned()),
        _ => return None,
    }
    let digits: Vec<u16> = (0..count).map(|_| b.be_u16()).collect::<Option<_>>()?;
    let at = |power: i32| {
        let index = usize::try_from(i32::from(weight) - power).ok();
        index.and_then(|i| digits.get(i)).copied().unwrap_or(0)
    };
    let text = |powers: &mut dyn Iterator<Item = i32>| {
        powers.fold(String::new(), |out, power| out + &format!("{:04}", at(power)))
    };
    let int = text(&mut (0..=i32::from(weight)).rev());
    let int = int.trim_start_matches('0');
    let groups = i32::try_from(scale.div_ceil(4)).ok()?;
    let frac = text(&mut (1..=groups).map(|power| -power));
    let sign = if sign == 0 { "" } else { "-" };
    let int = if int.is_empty() { "0" } else { int };
    let dot = if scale == 0 { "" } else { "." };
    Some(format!("{sign}{int}{dot}{}", frac.get(..scale)?))
}

/// An array with one dimension.
fn array(b: &mut Bytes) -> Option<Value> {
    let (dimensions, _nulls) = (b.be_i32()?, b.be_i32()?);
    let oid = u32::from_be_bytes(b.array()?);
    if dimensions == 0 {
        return Some(Value::Array(Vec::new()));
    }
    let count = usize::try_from(b.be_i32()?).ok()?;
    b.be_i32()?;
    if dimensions != 1 || count > MAX_ARRAY_ITEMS {
        return None;
    }
    let item = |_| {
        let value = |cell| from_binary(oid, cell).unwrap_or_else(|| readable(cell));
        Some(sized(b).ok()?.map_or(Value::Null, value))
    };
    (0..count).map(item).collect::<Option<_>>().map(Value::Array)
}
