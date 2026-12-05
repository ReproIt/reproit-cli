//! The one codec between the binary format of a Postgres value and the JSON
//! of a capture. Record makes JSON that redaction can read: text as
//! strings, numbers as numbers, NUMERIC as exact decimal text, a composite or
//! a range as an object. Types that hold no text (`HEX`) keep their exact
//! bytes as `\x` hex. Replay makes the same bytes again. A type of one
//! database gets its form from its recorded description through `Types`.

use std::fmt::Write as _;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta};
use serde_json::{Map, Value, json};

pub const BOOL: u32 = 16;
pub const BYTEA: u32 = 17;
pub const CHAR: u32 = 18;
pub const NAME: u32 = 19;
pub const INT8: u32 = 20;
pub const INT2: u32 = 21;
pub const INT4: u32 = 23;
pub const TEXT: u32 = 25;
pub const OID: u32 = 26;
pub const JSON: u32 = 114;
pub const FLOAT4: u32 = 700;
pub const FLOAT8: u32 = 701;
pub const UNKNOWN: u32 = 705;
pub const MONEY: u32 = 790;
pub const BPCHAR: u32 = 1042;
pub const VARCHAR: u32 = 1043;
pub const DATE: u32 = 1082;
pub const TIMESTAMP: u32 = 1114;
pub const TIMESTAMPTZ: u32 = 1184;
pub const NUMERIC: u32 = 1700;
pub const VOID: u32 = 2278;
pub const UUID: u32 = 2950;
pub const JSONB: u32 = 3802;
pub const RECORD: u32 = 2249;
/// "CHAR", OID, TIME, TIMETZ, INTERVAL, and the geometric, network, and bit
/// types, after BYTEA.
const HEX: [u32; 19] = [
    BYTEA, CHAR, OID, 1083, 600, 601, 602, 603, 604, 628, 650, 718, 774, 829, 869, 1186, 1266,
    1560, 1562,
];
/// The types whose values are text.
pub const TEXTS: [u32; 8] = [TEXT, VARCHAR, BPCHAR, NAME, UNKNOWN, VOID, JSON, JSONB];
/// The other types that the codec reads with no description.
const SCALARS: [u32; 13] = [
    BOOL,
    INT2,
    INT4,
    INT8,
    MONEY,
    FLOAT4,
    FLOAT8,
    NUMERIC,
    UUID,
    DATE,
    TIMESTAMP,
    TIMESTAMPTZ,
    RECORD,
];

const NUMERIC_NEGATIVE: u16 = 0x4000;
const NUMERIC_SPECIAL: [(u16, &str); 3] =
    [(0xC000, "NaN"), (0xD000, "Infinity"), (0xF000, "-Infinity")];
const DAY_MICROS: i64 = 86_400_000_000;
/// Postgres allows at most six array dimensions.
const MAX_DIMENSIONS: usize = 6;
const RANGE_EMPTY: u8 = 0x01;
const RANGE_FLAGS: u8 = 0x1E;
/// Each bound of a range: its key, and its inclusive and infinite flags.
const BOUNDS: [(&str, u8, u8); 2] = [("lower", 0x02, 0x08), ("upper", 0x04, 0x10)];

type Res<T> = Result<T, String>;

/// The form of the values of a type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec<'a> {
    /// The form of a type that Postgres defines, by its OID.
    Builtin(u32),
    /// `ltree`, `lquery`, and `ltxtquery`: a version byte, 1, and the text.
    Versioned,
    /// `hstore`: text keys and values, as a JSON object.
    Store,
    Array(u32),
    Composite(&'a [(String, u32)]),
    /// A range, by the OID of its subtype: an object with its bounds.
    Range(u32),
    /// A multirange, by the OID of its range type: an array of ranges.
    Multirange(u32),
}

/// The form of the values of each type, from the types that a result
/// describes. A type that it does not describe is `Codec::Builtin`.
pub trait Types {
    fn codec(&self, oid: u32) -> Res<Codec<'_>>;
}

/// Whether the codec reads `oid` with no description: a type that Postgres
/// defines and `sqlx` decodes.
pub fn is_builtin(oid: u32) -> bool {
    [&SCALARS[..], &TEXTS, &HEX]
        .iter()
        .any(|oids| oids.contains(&oid))
}

struct Reader<'a>(&'a [u8]);

/// One big-endian number of type `$t`.
macro_rules! read {
    ($r:expr, $t:ty) => {
        <$t>::from_be_bytes($r.bytes()?)
    };
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Res<&'a [u8]> {
        let split = self.0.split_at_checked(length);
        let (head, rest) = split.ok_or("a value is too short")?;
        self.0 = rest;
        Ok(head)
    }

    fn bytes<const N: usize>(&mut self) -> Res<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap_or([0; N]))
    }

    fn text(&mut self) -> Res<&'a str> {
        std::str::from_utf8(std::mem::take(&mut self.0)).map_err(|e| e.to_string())
    }

    /// One cell: its size, -1 for NULL, and its bytes.
    fn cell(&mut self, oid: u32, types: &dyn Types) -> Res<Value> {
        match usize::try_from(read!(self, i32)) {
            Err(_) => Ok(Value::Null),
            Ok(size) => to_json(oid, types, self.take(size)?),
        }
    }
}

/// One non-NULL value of type `oid` as JSON.
pub fn to_json(oid: u32, types: &dyn Types, bytes: &[u8]) -> Res<Value> {
    let mut r = Reader(bytes);
    let mut object = Map::new();
    let value = match types.codec(oid)? {
        // An anonymous record: the OID and the value of each field.
        Codec::Builtin(RECORD) => {
            let fields = (0..read!(r, i32)).map(|_| {
                let oid = read!(r, u32);
                Ok(json!([oid, r.cell(oid, types)?]))
            });
            Value::Array(fields.collect::<Res<_>>()?)
        }
        Codec::Builtin(oid) => scalar_json(oid, &mut r)?,
        Codec::Versioned => json!(r.take(1).and_then(|_| r.text())?),
        Codec::Store => {
            for _ in 0..read!(r, i32) {
                let key = r.cell(TEXT, types)?;
                let key = key.as_str().ok_or("an hstore key is NULL")?;
                object.insert(key.to_owned(), r.cell(TEXT, types)?);
            }
            Value::Object(object)
        }
        Codec::Array(element) => array_json(element, types, &mut r)?,
        Codec::Composite(fields) => {
            if usize::try_from(read!(r, i32)).ok() != Some(fields.len()) {
                return Err("a composite value has other fields than its type".into());
            }
            for (name, oid) in fields {
                r.take(4)?; // the OID of the field
                object.insert(name.clone(), r.cell(*oid, types)?);
            }
            Value::Object(object)
        }
        Codec::Range(subtype) => match read!(r, u8) {
            RANGE_EMPTY => json!({ "empty": true }),
            flags if flags & !RANGE_FLAGS == 0 => {
                for (key, inclusive, infinite) in BOUNDS {
                    let bound = match flags & infinite {
                        0 => r.cell(subtype, types)?,
                        _ => Value::Null,
                    };
                    object.insert(key.into(), bound);
                    object.insert(format!("{key}_inc"), json!(flags & inclusive != 0));
                }
                Value::Object(object)
            }
            flags => return Err(format!("a range has the unknown flags {flags:#04x}")),
        },
        Codec::Multirange(range) => {
            let ranges = (0..read!(r, i32)).map(|_| r.cell(range, types));
            Value::Array(ranges.collect::<Res<_>>()?)
        }
    };
    match r.0 {
        [] => Ok(value),
        _ => Err("a value is too long".into()),
    }
}

/// A one-dimensional array with a lower bound of 1 is a JSON array. Any
/// other array is an object with nested arrays as `items` and the lower
/// bound of each dimension, so replay makes the same bytes.
fn array_json(element: u32, types: &dyn Types, r: &mut Reader<'_>) -> Res<Value> {
    let dimensions = usize::try_from(read!(r, i32)).ok();
    let dimensions = dimensions.filter(|d| *d <= MAX_DIMENSIONS);
    let dimensions = dimensions.ok_or("an array has more than six dimensions")?;
    r.take(8)?; // the NULL flag and the element OID
    let sizes = (0..dimensions).map(|_| Ok((read!(r, i32), read!(r, i32))));
    let (lengths, lower_bounds): (Vec<i32>, Vec<i32>) =
        sizes.collect::<Res<Vec<_>>>()?.into_iter().unzip();
    let items = match lengths[..] {
        [] => json!([]),
        _ => nested_json(element, types, &lengths, r)?,
    };
    Ok(match lower_bounds[..] {
        [] | [1] => items,
        _ => json!({ "lower_bounds": lower_bounds, "items": items }),
    })
}

/// The cells of the dimensions `lengths`, the last one varying fastest.
fn nested_json(element: u32, types: &dyn Types, lengths: &[i32], r: &mut Reader<'_>) -> Res<Value> {
    let [length, rest @ ..] = lengths else {
        return r.cell(element, types);
    };
    let rows = (0..*length).map(|_| nested_json(element, types, rest, r));
    rows.collect::<Res<_>>().map(Value::Array)
}

fn scalar_json(oid: u32, r: &mut Reader<'_>) -> Res<Value> {
    let parsed = |text: &str| serde_json::from_str(text).map_err(|e| e.to_string());
    // NaN and the infinities have no JSON number.
    let float = |x: f64| json!(x).as_f64().map_or(json!(x.to_string()), Value::from);
    Ok(match oid {
        BOOL => json!(read!(r, u8) != 0),
        INT2 => json!(read!(r, i16)),
        INT4 => json!(read!(r, i32)),
        INT8 | MONEY => json!(read!(r, i64)),
        FLOAT4 => float(f64::from(read!(r, f32))),
        FLOAT8 => float(read!(r, f64)),
        NUMERIC => json!(numeric_text(r)?),
        UUID => json!(uuid::Uuid::from_bytes(r.bytes()?).to_string()),
        JSON => parsed(r.text()?)?,
        JSONB if read!(r, u8) == 1 => parsed(r.text()?)?,
        _ if TEXTS.contains(&oid) => json!(r.text()?),
        DATE => match read!(r, i32) {
            i32::MAX => json!("infinity"),
            i32::MIN => json!("-infinity"),
            days => json!(time_text(DATE, i64::from(days).saturating_mul(DAY_MICROS))?),
        },
        TIMESTAMP | TIMESTAMPTZ => match read!(r, i64) {
            i64::MAX => json!("infinity"),
            i64::MIN => json!("-infinity"),
            micros => json!(time_text(oid, micros)?),
        },
        _ if HEX.contains(&oid) => json!(format!("\\x{}", hex::encode(std::mem::take(&mut r.0)))),
        _ => return Err(format!("type OID {oid} is not supported")),
    })
}

/// Microseconds from 2000-01-01, the Postgres epoch, as ISO text.
fn time_text(oid: u32, micros: i64) -> Res<String> {
    let at = epoch().checked_add_signed(TimeDelta::microseconds(micros));
    let at = at.ok_or("a time is out of range")?;
    Ok(match oid {
        DATE => at.date().to_string(),
        TIMESTAMP => format!("{at:?}"),
        _ => at.and_utc().to_rfc3339(),
    })
}

fn epoch() -> NaiveDateTime {
    let day = NaiveDate::from_ymd_opt(2000, 1, 1);
    day.unwrap_or_default().into()
}

/// NUMERIC as decimal text, never through f64: the base-10000 digits, the
/// weight of the first digit, the sign, and the scale.
fn numeric_text(r: &mut Reader<'_>) -> Res<String> {
    let count = usize::try_from(read!(r, i16)).map_err(|e| e.to_string())?;
    let (weight, sign, scale) = (i32::from(read!(r, i16)), read!(r, u16), read!(r, u16));
    let digits: Vec<u16> = (0..count).map(|_| Ok(read!(r, u16))).collect::<Res<_>>()?;
    if let Some((_, text)) = NUMERIC_SPECIAL.iter().find(|(s, _)| *s == sign) {
        return Ok((*text).to_owned());
    }
    if sign & !NUMERIC_NEGATIVE != 0 || digits.iter().any(|d| *d >= 10_000) {
        return Err("a numeric value is not valid".into());
    }
    let digit = |i: i32| {
        let index = usize::try_from(i).unwrap_or(usize::MAX);
        digits.get(index).map_or(0, |d| *d)
    };
    let mut text = String::from(if sign == NUMERIC_NEGATIVE { "-" } else { "" });
    let first = if weight < 0 { 0 } else { digit(0) };
    let _ = write!(text, "{first}");
    for i in 1..=weight {
        let _ = write!(text, "{:04}", digit(i));
    }
    let mut fraction = String::new();
    for i in (weight + 1..).take(usize::from(scale).div_ceil(4)) {
        let _ = write!(fraction, "{:04}", digit(i));
    }
    fraction.truncate(scale.into());
    let point = if scale > 0 { "." } else { "" };
    Ok(format!("{text}{point}{fraction}"))
}

/// One recorded value of type `oid` in its binary format. `None` is NULL.
pub fn to_binary(oid: u32, types: &dyn Types, value: &Value) -> Res<Option<Vec<u8>>> {
    if value.is_null() {
        return Ok(None);
    }
    let mut out = Vec::new();
    let wrong = |what: &str| format!("{value} is not {what}");
    let object = || value.as_object().ok_or_else(|| wrong("an object"));
    match types.codec(oid)? {
        Codec::Builtin(RECORD) => {
            let fields = value.as_array().ok_or_else(|| wrong("an array"))?;
            out.extend(size(fields.len())?.to_be_bytes());
            for field in fields {
                let field = field.as_array().map(Vec::as_slice);
                let Some([oid, field]) = field else {
                    return Err(wrong("a record"));
                };
                let oid = number::<u32>(oid)?;
                out.extend(oid.to_be_bytes());
                write_cell(oid, types, field, &mut out)?;
            }
        }
        Codec::Builtin(oid) => scalar_binary(oid, value, &mut out)?,
        Codec::Versioned => {
            out.push(1);
            out.extend(value.as_str().ok_or_else(|| wrong("text"))?.as_bytes());
        }
        Codec::Store => {
            let object = object()?;
            out.extend(size(object.len())?.to_be_bytes());
            for (key, value) in object {
                write_cell(TEXT, types, &json!(key), &mut out)?;
                write_cell(TEXT, types, value, &mut out)?;
            }
        }
        Codec::Array(element) => array_binary(element, types, value, &mut out)?,
        Codec::Composite(fields) => {
            let object = object()?;
            out.extend(size(fields.len())?.to_be_bytes());
            for (name, oid) in fields {
                let field = object.get(name);
                let field = field.ok_or_else(|| format!("field {name} is missing"))?;
                out.extend(oid.to_be_bytes());
                write_cell(*oid, types, field, &mut out)?;
            }
        }
        Codec::Range(_) if object()?.get("empty") == Some(&json!(true)) => out.push(RANGE_EMPTY),
        Codec::Range(subtype) => {
            out.push(0); // the flags, which the bounds set
            for (key, inclusive, infinite) in BOUNDS {
                match object()?.get(key).unwrap_or(&Value::Null) {
                    Value::Null => out[0] |= infinite,
                    bound => write_cell(subtype, types, bound, &mut out)?,
                }
                match object()?.get(&format!("{key}_inc")) {
                    Some(Value::Bool(true)) => out[0] |= inclusive,
                    Some(Value::Bool(false)) => {}
                    _ => return Err(format!("{key}_inc of {value} is not a bool")),
                }
            }
        }
        Codec::Multirange(range) => {
            let ranges = value.as_array().ok_or_else(|| wrong("an array"))?;
            out.extend(size(ranges.len())?.to_be_bytes());
            for item in ranges {
                write_cell(range, types, item, &mut out)?;
            }
        }
    }
    Ok(Some(out))
}

/// An array in the form that `array_json` makes.
fn array_binary(element: u32, types: &dyn Types, value: &Value, out: &mut Vec<u8>) -> Res<()> {
    let wrong = || format!("{value} is not an array");
    let (lower_bounds, items) = if let Value::Array(items) = value {
        (vec![1; usize::from(!items.is_empty())], value)
    } else {
        let bounds = value.get("lower_bounds").and_then(Value::as_array);
        let bounds = bounds.ok_or_else(wrong)?.iter().map(number::<i32>);
        let items = value.get("items").ok_or_else(wrong)?;
        (bounds.collect::<Res<Vec<_>>>()?, items)
    };
    if lower_bounds.len() > MAX_DIMENSIONS {
        return Err("an array has more than six dimensions".into());
    }
    // The length of each dimension, from the first item at each level.
    let (mut lengths, mut first) = (Vec::new(), items);
    for _ in &lower_bounds {
        let row = first.as_array().ok_or_else(wrong)?;
        lengths.push(size(row.len())?);
        first = row.first().unwrap_or(&Value::Null);
    }
    let (start, mut nulls) = (out.len(), false);
    let header = [size(lengths.len())?, 0, element.cast_signed()];
    let sizes = lengths
        .iter()
        .zip(&lower_bounds)
        .flat_map(|(l, b)| [*l, *b]);
    out.extend(header.into_iter().chain(sizes).flat_map(i32::to_be_bytes));
    if !lengths.is_empty() {
        nested_binary(element, types, items, &lengths, out, &mut nulls)?;
    }
    out[start + 7] = u8::from(nulls); // the NULL flag, a big-endian i32
    Ok(())
}

fn nested_binary(
    element: u32,
    types: &dyn Types,
    value: &Value,
    lengths: &[i32],
    out: &mut Vec<u8>,
    nulls: &mut bool,
) -> Res<()> {
    let [length, rest @ ..] = lengths else {
        *nulls |= value.is_null();
        return write_cell(element, types, value, out);
    };
    let items = value
        .as_array()
        .filter(|items| size(items.len()) == Ok(*length));
    let items = items.ok_or_else(|| format!("{value} is not an array of {length} items"))?;
    let mut next = |item| nested_binary(element, types, item, rest, out, nulls);
    items.iter().try_for_each(&mut next)
}

/// One cell of type `oid`, as in a data row or an array: its size, -1 for
/// NULL, and its bytes.
pub fn write_cell(oid: u32, types: &dyn Types, value: &Value, out: &mut Vec<u8>) -> Res<()> {
    let bytes = to_binary(oid, types, value)?;
    let length = bytes.as_ref().map_or(Ok(-1), |b| size(b.len()))?;
    out.extend(length.to_be_bytes());
    out.extend(bytes.unwrap_or_default());
    Ok(())
}

fn size(length: usize) -> Res<i32> {
    i32::try_from(length).map_err(|_| format!("{length} items are too many"))
}

fn number<T: TryFrom<i64>>(value: &Value) -> Res<T> {
    let Some(number) = value.as_i64() else {
        return Err(format!("{value} is not an integer"));
    };
    T::try_from(number).map_err(|_| format!("{value} is out of range"))
}

fn scalar_binary(oid: u32, value: &Value, out: &mut Vec<u8>) -> Res<()> {
    let wrong = |e: &dyn std::fmt::Display| format!("{value}: {e}");
    let text = || value.as_str().ok_or_else(|| wrong(&"not text"));
    let named = value.as_str().and_then(|text| text.parse().ok());
    let float = || value.as_f64().or(named).ok_or_else(|| wrong(&"float"));
    let truth = value.as_bool().ok_or_else(|| wrong(&"not a bool"));
    let uuid = |text| uuid::Uuid::parse_str(text).map_err(|e| wrong(&e));
    match oid {
        BOOL => out.push(u8::from(truth?)),
        INT2 => out.extend(number::<i16>(value)?.to_be_bytes()),
        INT4 => out.extend(number::<i32>(value)?.to_be_bytes()),
        INT8 | MONEY => out.extend(number::<i64>(value)?.to_be_bytes()),
        #[expect(clippy::cast_possible_truncation, reason = "it came from an f32")]
        FLOAT4 => out.extend((float()? as f32).to_be_bytes()),
        FLOAT8 => out.extend(float()?.to_be_bytes()),
        NUMERIC => numeric_binary(text()?, out)?,
        UUID => out.extend(uuid(text()?)?.into_bytes()),
        JSON => out.extend(value.to_string().as_bytes()),
        // The binary jsonb format is a version byte, 1, and the text.
        JSONB => out.extend([&[1][..], value.to_string().as_bytes()].concat()),
        _ if TEXTS.contains(&oid) => out.extend(text()?.as_bytes()),
        DATE | TIMESTAMP | TIMESTAMPTZ => out.extend(time_binary(oid, text()?)?),
        _ if HEX.contains(&oid) => {
            let hex_text = text()?.strip_prefix("\\x").ok_or_else(|| wrong(&"hex"))?;
            out.extend(hex::decode(hex_text).map_err(|e| wrong(&e))?);
        }
        _ => return Err(format!("type OID {oid} is not supported")),
    }
    Ok(())
}

/// ISO text as microseconds from the Postgres epoch, or days for a `DATE`.
/// The infinities are the largest and smallest values.
fn time_binary(oid: u32, text: &str) -> Res<Vec<u8>> {
    let at = match text {
        "infinity" if oid == DATE => return Ok(i32::MAX.to_be_bytes().to_vec()),
        "-infinity" if oid == DATE => return Ok(i32::MIN.to_be_bytes().to_vec()),
        "infinity" => return Ok(i64::MAX.to_be_bytes().to_vec()),
        "-infinity" => return Ok(i64::MIN.to_be_bytes().to_vec()),
        _ if oid == DATE => text.parse::<NaiveDate>().map(NaiveDateTime::from),
        _ if oid == TIMESTAMP => text.parse(),
        _ => DateTime::parse_from_rfc3339(text).map(|at| at.naive_utc()),
    };
    let micros = (at.map_err(|e| format!("{text}: {e}"))? - epoch()).num_microseconds();
    let micros = micros.ok_or_else(|| format!("{text} is out of range"))?;
    Ok(match i32::try_from(micros / DAY_MICROS) {
        Ok(days) if oid == DATE => days.to_be_bytes().to_vec(),
        _ => micros.to_be_bytes().to_vec(),
    })
}

/// Decimal text as NUMERIC: the digits in groups of four from the point.
fn numeric_binary(text: &str, out: &mut Vec<u8>) -> Res<()> {
    let special = NUMERIC_SPECIAL.iter().find(|(_, t)| *t == text);
    let (negative, body) = text.strip_prefix('-').map_or((false, text), |b| (true, b));
    let (int, fraction) = body.split_once('.').unwrap_or((body, ""));
    let digits = int.bytes().chain(fraction.bytes());
    if special.is_none() && (int.is_empty() || !digits.clone().all(|b| b.is_ascii_digit())) {
        return Err(format!("{text} is not a decimal number"));
    }
    let (int_width, fraction_width) = (int.len().div_ceil(4) * 4, fraction.len().div_ceil(4) * 4);
    let all = match special {
        Some(_) => String::new(),
        None => format!("{int:0>int_width$}{fraction:0<fraction_width$}"),
    };
    let group = |c: &[u8]| c.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0'));
    let mut groups: Vec<u16> = all.as_bytes().chunks(4).map(group).collect();
    let zeros = groups.iter().take_while(|g| **g == 0).count();
    groups.drain(..zeros);
    while groups.last() == Some(&0) {
        groups.pop();
    }
    let weight = int_width / 4;
    let weight = if groups.is_empty() {
        0
    } else {
        i64::try_from(weight).unwrap_or(i64::MAX) - 1 - i64::try_from(zeros).unwrap_or(0)
    };
    let sign = match special {
        Some((sign, _)) => *sign,
        None if negative && !groups.is_empty() => NUMERIC_NEGATIVE,
        None => 0,
    };
    let too_large = |_| format!("{text} is too large for NUMERIC");
    let count = i16::try_from(groups.len()).map_err(too_large)?;
    let scale = u16::try_from(fraction.len()).map_err(too_large)?;
    out.extend(count.to_be_bytes());
    out.extend(i16::try_from(weight).map_err(too_large)?.to_be_bytes());
    out.extend(sign.to_be_bytes());
    out.extend(scale.to_be_bytes());
    out.extend(groups.iter().flat_map(|g| g.to_be_bytes()));
    Ok(())
}

#[cfg(test)]
mod tests;
