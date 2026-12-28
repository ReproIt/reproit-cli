//! Rows, command tags, and errors from recorded Postgres reply bytes.

use reproit_proxy::{PgFrame, pg_frame};
use serde_json::Value;

use super::bytes::{
    Bytes, Column, DbError, Decoded, ResultSet, clock, date, float, json_or_text, number, readable,
    timestamp, uuid,
};

const NUMBERS: &[u32] = &[20, 21, 23, 26, 700, 701, 1700];
const TIMES: &[u32] = &[1082, 1083, 1114, 1184, 1186, 1266];
const JSON: u32 = 114;
const JSONB: u32 = 3802;
const ARRAYS: &[u32] = &[
    199, 1000, 1005, 1007, 1009, 1014, 1015, 1016, 1021, 1022, 1115, 1182, 1185, 1231, 2951, 3807,
];
const MAX_ARRAY_ITEMS: usize = 10_000;

/// One column of a `RowDescription`.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: String,
    pub oid: u32,
    /// `None` when a statement was described, not a portal: the Bind picks the format later, and
    /// a capture does not hold it.
    pub binary: Option<bool>,
}

pub type Cells = Vec<Option<Vec<u8>>>;

pub fn frames(mut wire: &[u8]) -> Option<Vec<PgFrame>> {
    let mut out = Vec::new();
    while !wire.is_empty() {
        let (frame, used) = pg_frame(wire).ok()??;
        out.push(frame);
        wire = &wire[used..];
    }
    Some(out)
}

pub fn fields(body: &[u8], statement: bool) -> Option<Vec<Field>> {
    let mut b = Bytes(body);
    let count = b.be_u16()?;
    (0..count)
        .map(|_| {
            let name = b.cstr()?;
            b.take(6)?;
            let oid = u32::from_be_bytes(b.array()?);
            b.take(6)?;
            let binary = b.be_u16()? == 1;
            Some(Field { name, oid, binary: (!statement || binary).then_some(binary) })
        })
        .collect()
}

/// The first row description in `wire`. A prepared statement is described once, and its later
/// runs have rows with no description.
pub fn description(wire: &[u8]) -> Option<Vec<Field>> {
    let frames = frames(wire)?;
    let at = frames.iter().position(|f| f.tag == b'T')?;
    let statement = frames[..at].iter().any(|f| f.tag == b't');
    fields(&frames[at].body, statement)
}

/// `known` describes the rows when the reply does not.
pub fn decode(wire: &[u8], known: Option<&[Field]>) -> Option<Decoded> {
    let mut out = Decoded::default();
    let (mut current, mut raw): (Option<Vec<Field>>, Vec<Cells>) = (None, Vec::new());
    let mut statement = false;
    for PgFrame { tag, body } in frames(wire)? {
        match tag {
            b't' => statement = true,
            b'T' => current = Some(fields(&body, std::mem::take(&mut statement))?),
            b'D' => raw.push(cells(&body)?),
            b'C' | b's' => {
                let command = (tag == b'C').then(|| Bytes(&body).cstr()).flatten();
                let known = known.filter(|_| !raw.is_empty()).map(<[Field]>::to_vec);
                let fields = current.take().or(known);
                out.results.push(result(
                    fields,
                    std::mem::take(&mut raw),
                    command,
                    &mut out.unnamed,
                ));
            }
            b'E' => out.error = Some(error(&body)?),
            _ => {}
        }
    }
    Some(out)
}

pub fn cells(body: &[u8]) -> Option<Cells> {
    let mut b = Bytes(body);
    let count = b.be_u16()?;
    (0..count)
        .map(|_| match b.be_i32()? {
            -1 => Some(None),
            len => b.take(usize::try_from(len).ok()?).map(|cell| Some(cell.to_vec())),
        })
        .collect()
}

fn result(
    fields: Option<Vec<Field>>,
    raw: Vec<Cells>,
    command: Option<String>,
    unnamed: &mut bool,
) -> ResultSet {
    let width = raw.first().map_or(0, Vec::len);
    let usable = fields.filter(|f| raw.iter().all(|row| row.len() == f.len()));
    if usable.is_none() && raw.is_empty() {
        return ResultSet { command, ..ResultSet::default() };
    }
    let fields = usable.unwrap_or_else(|| {
        *unnamed = true;
        let field = |n| Field { name: format!("column{n}"), oid: 0, binary: Some(false) };
        (1..=width).map(field).collect()
    });
    // A driver asks for one format in all columns, so one cell that is no text shows it.
    let is_text = |f: &Field, cell: &Option<Vec<u8>>| {
        f.binary.is_some() || cell.as_deref().is_none_or(|c| fits_text(f.oid, c))
    };
    let binary = !raw.iter().all(|row| fields.iter().zip(row).all(|(f, cell)| is_text(f, cell)));
    let value = |f: &Field, cell: Option<Vec<u8>>| match cell {
        None => Value::Null,
        Some(c) if holds_fields(f.oid, &c) => {
            format!("<composite value, {} bytes>", c.len()).into()
        }
        Some(c) if f.binary.unwrap_or(binary) => {
            from_binary(f.oid, &c).unwrap_or_else(|| readable(&c))
        }
        Some(c) => from_text(f.oid, &c),
    };
    let rows = raw
        .into_iter()
        .map(|row| fields.iter().zip(row).map(|(f, cell)| value(f, cell)).collect())
        .collect();
    let columns = fields.into_iter().map(|f| Column {
        name: f.name,
        origin: String::new(),
        text: !NUMBERS.contains(&f.oid) && !TIMES.contains(&f.oid),
    });
    ResultSet { columns: Some(columns.collect()), rows, command, affected_rows: None }
}

/// True when `cell` reads as the text form of its type. The binary forms of these types have a
/// fixed length that the text form does not have, or bytes that are no digits.
pub fn fits_text(oid: u32, cell: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(cell) else { return false };
    match oid {
        16 => matches!(text, "t" | "f"),
        _ if NUMBERS.contains(&oid) => text.parse::<f64>().is_ok(),
        1082 | 1114 | 1184 => cell.len() > 8 || text.ends_with("infinity"),
        1083 => text.contains(':'),
        2950 => cell.len() == 36,
        JSONB => cell.first() != Some(&1),
        _ if ARRAYS.contains(&oid) => text.starts_with(['{', '[']),
        _ => true,
    }
}

/// A whole row, or a type of an extension such as `hstore`: it holds fields whose names or
/// limits the reply does not give, so nothing can mask one of them.
fn holds_fields(oid: u32, cell: &[u8]) -> bool {
    const RECORD: u32 = 2249;
    const RECORDS: u32 = 2287;
    const FIRST_USER_OID: u32 = 16_384;
    let starts = [&b"("[..], b"{\"(", b"{("].iter().any(|start| cell.starts_with(start));
    let binary = cell.contains(&0);
    matches!(oid, RECORD | RECORDS)
        || oid >= FIRST_USER_OID && (starts || binary || cell.windows(2).any(|w| w == b"=>"))
}

fn from_text(oid: u32, cell: &[u8]) -> Value {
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

pub fn from_binary(oid: u32, cell: &[u8]) -> Option<Value> {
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
        1114 => timestamp(i64::from_be_bytes(b.array()?))?.into(),
        1184 => (timestamp(i64::from_be_bytes(b.array()?))? + "+00").into(),
        1700 => numeric(&mut b)?.into(),
        2950 => uuid(cell)?.into(),
        JSON => json_or_text(std::str::from_utf8(cell).ok()?),
        JSONB => json_or_text(std::str::from_utf8(cell.get(1..)?).ok()?),
        _ if ARRAYS.contains(&oid) => array(&mut b)?,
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
    let item = |_| match b.be_i32()? {
        -1 => Some(Value::Null),
        len => {
            let cell = b.take(usize::try_from(len).ok()?)?;
            Some(from_binary(oid, cell).unwrap_or_else(|| readable(cell)))
        }
    };
    (0..count).map(item).collect::<Option<_>>().map(Value::Array)
}

fn error(body: &[u8]) -> Option<DbError> {
    let (mut b, mut out) = (Bytes(body), DbError::default());
    loop {
        let (kind, text) = match b.u8()? {
            0 => return Some(out),
            kind => (kind, b.cstr()?),
        };
        match kind {
            b'C' => out.code = text,
            b'M' => out.message = text,
            b'D' => out.detail = Some(text),
            _ => {}
        }
    }
}
