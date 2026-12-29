//! `MySQL` replies: the packets, and the rows of each result with the type of each cell.

use serde_json::Value;

use super::bytes::{Bytes, float, json_or_text, number, plain_text, readable};
use super::{Cells, Class, Column, DbError, Decoded, ResultSet};

const UNSIGNED: u16 = 0x0020;
const SESSION_CHANGED: u16 = 0x4000;
const JSON: u8 = 0xF5;
const TIME: u8 = 0x0B;
/// An EOF packet, which newer clients replace with a longer OK packet.
const EOF_LEN: usize = 5;

/// A column of a result.
#[derive(Clone, Debug)]
pub struct Field {
    pub column: Column,
    kind: u8,
    unsigned: bool,
}

/// A packet: its number and its payload.
pub type Packet<'a> = (u8, &'a [u8]);

/// The packets of one result with rows.
#[derive(Clone, Debug)]
pub struct Table<'a> {
    /// The number of columns.
    pub count: Packet<'a>,
    pub columns: Vec<Packet<'a>>,
    /// The end of the columns, which newer clients turn off.
    pub eof: Option<Packet<'a>>,
    /// The number and the cells of each row.
    pub rows: Vec<(u8, Cells)>,
    /// The end of the rows, or an error.
    pub end: Packet<'a>,
    pub fields: Vec<Field>,
    /// The protocol of the rows, which the reply does not say.
    pub binary: bool,
}

/// What a statement gives: one of these for each of its results.
#[derive(Clone, Debug)]
pub enum Part<'a> {
    Ok(Packet<'a>),
    Error(Packet<'a>),
    Table(Table<'a>),
}

#[must_use]
pub fn packets(wire: &[u8]) -> Option<Vec<Packet<'_>>> {
    let (mut b, mut out) = (Bytes(wire), Vec::new());
    while !b.0.is_empty() {
        let [x, y, z, seq] = b.array()?;
        let len = usize::try_from(u32::from_le_bytes([x, y, z, 0])).ok()?;
        out.push((seq, b.take(len)?));
    }
    Some(out)
}

/// Reads the reply to a statement that ran. A reply to a prepare has no rows, see [`packets`].
#[must_use]
pub fn read(wire: &[u8]) -> Option<Vec<Part<'_>>> {
    let (mut out, mut rest) = (Vec::new(), packets(wire)?.into_iter());
    while let Some(packet) = rest.next() {
        out.push(match packet.1.first()? {
            0xFF => Part::Error(packet),
            0 => Part::Ok(packet),
            0xFB => return None,
            _ => Part::Table(table(packet, &mut rest)?),
        });
    }
    Some(out)
}

fn table<'a>(count: Packet<'a>, rest: &mut std::vec::IntoIter<Packet<'a>>) -> Option<Table<'a>> {
    let width = usize::try_from(lenenc(&mut Bytes(count.1))?).ok()?;
    let columns = (0..width).map(|_| rest.next()).collect::<Option<Vec<_>>>()?;
    let fields = columns.iter().map(|(_, payload)| field(payload)).collect::<Option<Vec<_>>>()?;
    // Without this packet, the first one is a row or the end, and the end is the last packet.
    let has_eof = matches!(rest.as_slice(), [(_, first), _, ..] if is_short_eof(first));
    let eof = if has_eof { rest.next() } else { None };
    let mut data = Vec::new();
    let end = loop {
        let packet = rest.next()?;
        if is_eof(packet.1) || packet.1.first() == Some(&0xFF) {
            break packet;
        }
        data.push(packet);
    };
    let all = |row: fn(&[Field], &[u8]) -> Option<Cells>| {
        data.iter().map(|(seq, payload)| Some((*seq, row(&fields, payload)?))).collect()
    };
    // A binary row starts with 0, and all of its bytes must fit the columns, which a text row
    // with an empty first cell does not do.
    let binary: Option<Vec<_>> = all(binary_row);
    let is_binary = binary.is_some();
    let rows = binary.or_else(|| all(text_row))?;
    Some(Table { count, columns, eof, rows, end, fields, binary: is_binary })
}

/// The values of a reply. `None` when it cannot be read, or holds nothing.
#[must_use]
pub fn decode(wire: &[u8]) -> Option<Decoded> {
    let (mut out, parts) = (Decoded::default(), read(wire)?);
    if parts.is_empty() {
        return None;
    }
    for part in parts {
        let failed = match part {
            Part::Error(packet) => Some(packet),
            Part::Ok((_, payload)) => {
                let affected_rows = Some(lenenc(&mut Bytes(payload.get(1..)?))?);
                out.results.push(ResultSet { affected_rows, ..ResultSet::default() });
                None
            }
            Part::Table(table) => {
                out.results.push(table.result());
                Some(table.end).filter(|(_, payload)| !is_eof(payload))
            }
        };
        if let Some((_, payload)) = failed {
            out.error = Some(error(payload)?);
        }
    }
    Some(out)
}

impl Table<'_> {
    fn result(&self) -> ResultSet {
        let value = |(f, cell): (&Field, &Option<Vec<u8>>)| {
            cell.as_ref().map_or(Value::Null, |cell| f.value(self.binary, cell))
        };
        let row = |(_, row): &(u8, Cells)| self.fields.iter().zip(row).map(value).collect();
        let columns = Some(self.fields.iter().map(|f| f.column.clone()).collect());
        ResultSet { columns, rows: self.rows.iter().map(row).collect(), ..ResultSet::default() }
    }

    /// The payload of a row in the protocol of the table.
    #[must_use]
    pub fn row(&self, cells: &Cells) -> Vec<u8> {
        row(self.binary, cells, |at| self.fields[at].fixed_len().is_some())
    }
}

/// The payload of a row. A cell of a type with a fixed size has no length in the binary protocol,
/// which starts a row with a 0 and a bitmap of the NULLs.
pub fn row<T: AsRef<[u8]>>(
    binary: bool,
    cells: &[Option<T>],
    is_fixed: impl Fn(usize) -> bool,
) -> Vec<u8> {
    let mut out = if binary { vec![0; 1 + null_bytes(cells.len())] } else { Vec::new() };
    for (at, cell) in cells.iter().enumerate() {
        match cell {
            None if binary => out[1 + (at + 2) / 8] |= 1 << ((at + 2) % 8),
            None => out.push(0xFB),
            Some(cell) if binary && is_fixed(at) => out.extend(cell.as_ref()),
            Some(cell) => put(&mut out, cell.as_ref()),
        }
    }
    out
}

#[must_use]
pub fn is_eof(payload: &[u8]) -> bool {
    payload.first() == Some(&0xFE)
}

/// True for an EOF packet that is no OK packet.
#[must_use]
pub fn is_short_eof(payload: &[u8]) -> bool {
    is_eof(payload) && payload.len() == EOF_LEN
}

fn error(payload: &[u8]) -> Option<DbError> {
    let code = Bytes(payload.get(1..)?).le_u16()?.to_string();
    let message = String::from_utf8_lossy(error_message(payload)?.1).into_owned();
    Some(DbError { code, message, detail: None })
}

/// An error packet without its message, and the message.
#[must_use]
pub fn error_message(payload: &[u8]) -> Option<(&[u8], &[u8])> {
    payload.split_at_checked(if payload.get(3) == Some(&b'#') { 9 } else { 3 })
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

fn lenenc_bytes<'a>(b: &mut Bytes<'a>) -> Option<&'a [u8]> {
    let len = usize::try_from(lenenc(b)?).ok()?;
    b.take(len)
}

/// Adds `bytes` after their length.
pub fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    put_number(out, bytes.len() as u64);
    out.extend(bytes);
}

pub fn put_number(out: &mut Vec<u8>, n: u64) {
    let bytes = n.to_le_bytes();
    let (mark, len): (&[u8], _) = match n {
        0..=0xFA => (&[], 1),
        0xFB..=0xFFFF => (&[0xFC], 2),
        0x1_0000..=0xFF_FFFF => (&[0xFD], 3),
        _ => (&[0xFE], 8),
    };
    out.extend([mark, &bytes[..len]].concat());
}

fn field(payload: &[u8]) -> Option<Field> {
    let mut b = Bytes(payload);
    let mut parts = [""; 6];
    for part in &mut parts {
        *part = std::str::from_utf8(lenenc_bytes(&mut b)?).ok()?;
    }
    b.take(7)?;
    let kind = b.u8()?;
    let unsigned = b.le_u16()? & UNSIGNED != 0;
    let column = Column { name: parts[4].into(), origin: parts[5].into(), text: true };
    let mut field = Field { column, kind, unsigned };
    field.column.text = field.class() == Class::Text;
    Some(field)
}

/// A column definition with other names: catalog, schema, table, real table, name, real name. The
/// bytes after them stay.
pub fn renamed(payload: &[u8], mut name: impl FnMut(usize, &str) -> String) -> Option<Vec<u8>> {
    let (mut b, mut out) = (Bytes(payload), Vec::new());
    for at in 0..6 {
        let old = std::str::from_utf8(lenenc_bytes(&mut b)?).ok()?;
        put(&mut out, name(at, old).as_bytes());
    }
    out.extend(b.0);
    Some(out)
}

/// An OK packet without the state of the session, which can name the database. Its text stays when
/// `keeps` accepts it.
pub fn plain_ok(payload: &[u8], keeps: impl Fn(&str) -> bool) -> Option<Vec<u8>> {
    let mut b = Bytes(payload.get(1..)?);
    let (affected, id) = (lenenc(&mut b)?, lenenc(&mut b)?);
    let (status, warnings) = (b.le_u16()?, b.le_u16()?);
    let mut out = vec![payload[0]];
    put_number(&mut out, affected);
    put_number(&mut out, id);
    out.extend((status & !SESSION_CHANGED).to_le_bytes());
    out.extend(warnings.to_le_bytes());
    let info = lenenc_bytes(&mut Bytes(b.0)).unwrap_or(b.0);
    if std::str::from_utf8(info).is_ok_and(keeps) {
        // The length before the text depends on the client, so a text that ends the packet stays.
        if b.0.ends_with(info) {
            out.extend(b.0);
        } else {
            put(&mut out, info);
        }
    }
    Some(out)
}

fn text_row(fields: &[Field], payload: &[u8]) -> Option<Cells> {
    let mut b = Bytes(payload);
    let cell = |_| match b.0.first() {
        Some(0xFB) => b.take(1).map(|_| None),
        _ => lenenc_bytes(&mut b).map(|cell| Some(cell.to_vec())),
    };
    let row = fields.iter().map(cell).collect::<Option<_>>()?;
    b.0.is_empty().then_some(row)
}

fn null_bytes(columns: usize) -> usize {
    (columns + 9) / 8
}

fn binary_row(fields: &[Field], payload: &[u8]) -> Option<Cells> {
    let mut b = Bytes(payload);
    if b.u8()? != 0 {
        return None;
    }
    let nulls = b.take(null_bytes(fields.len()))?;
    let cell = |(at, field): (usize, &Field)| {
        if nulls[(at + 2) / 8] & (1 << ((at + 2) % 8)) != 0 {
            return Some(None);
        }
        let cell = match field.fixed_len() {
            Some(len) => b.take(len)?,
            None => lenenc_bytes(&mut b)?,
        };
        // A value that its type cannot hold shows that the row is no binary one.
        field.binary_value(cell).map(|_| Some(cell.to_vec()))
    };
    let row = fields.iter().enumerate().map(cell).collect::<Option<_>>()?;
    b.0.is_empty().then_some(row)
}

/// The length of a binary cell of a type with a fixed size.
#[must_use]
pub fn fixed_len(kind: u8) -> Option<usize> {
    match kind {
        0x01 => Some(1),
        0x02 | 0x0D => Some(2),
        0x03 | 0x04 | 0x09 => Some(4),
        0x05 | 0x08 => Some(8),
        _ => None,
    }
}

impl Field {
    #[must_use]
    pub fn class(&self) -> Class {
        match self.kind {
            0..=0x05 | 0x08 | 0x09 | 0x0D | 0xF6 => Class::Number,
            0x07 | 0x0A | 0x0C => Class::Date,
            TIME => Class::Plain,
            _ => Class::Text,
        }
    }

    fn fixed_len(&self) -> Option<usize> {
        fixed_len(self.kind)
    }

    fn value(&self, binary: bool, cell: &[u8]) -> Value {
        if binary {
            return self.binary_value(cell).unwrap_or_else(|| readable(cell));
        }
        match std::str::from_utf8(cell) {
            Ok(text) if self.fixed_len().is_some() => number(text),
            Ok(text) if self.kind == JSON => json_or_text(text),
            _ => readable(cell),
        }
    }

    fn binary_value(&self, cell: &[u8]) -> Option<Value> {
        let mut b = Bytes(cell);
        Some(match (self.kind, self.unsigned) {
            (0x04, _) => float(f64::from(f32::from_le_bytes(b.array()?))),
            (0x05, _) => float(f64::from_le_bytes(b.array()?)),
            (_, unsigned) if self.fixed_len().is_some() => {
                let mut wide = [0; 8];
                wide[..cell.len()].copy_from_slice(cell);
                let shift = 64 - 8 * cell.len();
                // The shifts copy the sign bit into the bytes in front.
                let signed = i64::from_le_bytes(wide) << shift >> shift;
                if unsigned { u64::from_le_bytes(wide).into() } else { signed.into() }
            }
            _ if matches!(self.class(), Class::Date | Class::Plain) => {
                moment(self.kind, cell)?.into()
            }
            (JSON, _) => json_or_text(std::str::from_utf8(cell).ok()?),
            _ => readable(cell),
        })
    }

    /// The text form of a cell, for a writer that changes its value. A cell that is no text is in
    /// hex: a `BLOB` can hold any bytes, so the new text fits it.
    #[must_use]
    pub fn text(&self, binary: bool, cell: &[u8]) -> String {
        let typed = binary
            && (self.fixed_len().is_some() || self.class() != Class::Text)
            && !matches!(self.kind, 0 | 0xF6);
        let text = match typed.then(|| self.binary_value(cell)).flatten() {
            Some(Value::String(text)) => Some(text),
            Some(value) => Some(value.to_string()),
            None => plain_text(cell).map(str::to_owned),
        };
        text.unwrap_or_else(|| hex::encode(cell))
    }

    /// The cell for a `text` that a writer put in the place of an old one.
    #[must_use]
    pub fn cell(&self, binary: bool, text: &str) -> Option<Vec<u8>> {
        Some(match (self.kind, self.fixed_len()) {
            (0x04, _) if binary => text.parse::<f32>().ok()?.to_le_bytes().to_vec(),
            (0x05, _) if binary => text.parse::<f64>().ok()?.to_le_bytes().to_vec(),
            (_, Some(len)) if binary => text.parse::<i128>().ok()?.to_le_bytes()[..len].to_vec(),
            // 2000-01-01, which is the only date that a writer puts.
            _ if binary && self.class() == Class::Date => vec![0xD0, 0x07, 1, 1],
            _ => text.as_bytes().to_vec(),
        })
    }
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
