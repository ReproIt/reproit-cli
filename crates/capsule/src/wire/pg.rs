//! Postgres replies: the messages, and the rows of each statement with the type and the format of
//! each cell.

use serde_json::Value;

use reproit_record::parse_uuid;

use super::bytes::{Bytes, plain_text, readable};
use super::{Cells, Class, Column, DbError, Decoded, ResultSet};
use value::{fits_text, from_binary, from_text, holds_fields, is_array};

mod value;

const BOOL: u32 = 16;
const BYTEA: u32 = 17;
const JSON: u32 = 114;
const JSONB: u32 = 3802;
const NUMERIC: u32 = 1700;
const UUID: u32 = 2950;
const NUMBERS: [u32; 7] = [20, 21, 23, 26, 700, 701, NUMERIC];
const DATES: [u32; 3] = [1082, 1114, 1184];
/// Times of day, intervals, `money`, and the internal IDs of rows.
const PLAIN: [u32; 8] = [BOOL, 1083, 1186, 1266, 790, 27, 28, 29];
/// Array types with the type of their items.
const ARRAYS: [(u32, u32); 21] = [
    (199, JSON),
    (1000, BOOL),
    (1001, BYTEA),
    // `name[]`, as the names of the fields of a composite type.
    (1003, 19),
    (1005, 21),
    (1007, 23),
    (1016, 20),
    (1021, 700),
    (1022, 701),
    (1028, 26),
    (1231, NUMERIC),
    (1115, 1114),
    (1182, 1082),
    (1185, 1184),
    (1183, 1083),
    (1009, 25),
    (1015, 25),
    (1014, 25),
    (2951, UUID),
    (1041, 869),
    (3807, JSONB),
];
const MAX_ARRAY_DIMENSIONS: usize = 6;

/// One column of a `RowDescription`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub oid: u32,
    /// `None` when a statement was described, not a portal: the Bind picks the format later, and
    /// a capture does not hold it. A [`Table`] has the format that its cells show.
    pub binary: Option<bool>,
}

/// The rows of one execution of a statement.
#[derive(Clone, Debug)]
pub struct Table {
    pub fields: Vec<Field>,
    /// False when nothing describes the rows. The names are then empty.
    pub named: bool,
    pub rows: Vec<Cells>,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub tag: u8,
    /// Empty for a row, whose cells are in its table.
    pub body: Vec<u8>,
    /// The table of a description, a row, or the end of a statement.
    pub table: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub messages: Vec<Message>,
    pub tables: Vec<Table>,
}

fn message<'a>(b: &mut Bytes<'a>) -> Option<(u8, &'a [u8])> {
    let (tag, len) = (b.u8()?, usize::try_from(b.be_i32()?).ok()?);
    b.take(len.checked_sub(4)?).map(|body| (tag, body))
}

/// `known` describes the rows when the reply does not.
#[must_use]
pub fn read(wire: &[u8], known: Option<&[Field]>) -> Option<Reply> {
    let (mut b, mut out) = (Bytes(wire), Reply::default());
    let (mut statement, mut described) = (false, None);
    let mut open: Option<usize> = None;
    while !b.0.is_empty() {
        let (tag, body) = message(&mut b)?;
        match tag {
            b't' => statement = true,
            b'T' => {
                described = Some(fields(body, std::mem::take(&mut statement))?);
                open = Some(out.table(described.clone()));
            }
            b'D' => {
                let fields = || described.clone().or_else(|| known.map(<[Field]>::to_vec));
                let at = open.unwrap_or_else(|| out.table(fields()));
                out.tables[at].rows.push(cells(body)?);
                open = Some(at);
            }
            _ => {}
        }
        let body = if tag == b'D' { Vec::new() } else { body.to_vec() };
        out.messages.push(Message { tag, body, table: open });
        // A portal that stops at its row limit (`s`) goes on with the same columns.
        if matches!(tag, b'C' | b's') {
            open = None;
        }
        if tag == b'C' {
            described = None;
        }
    }
    out.tables.iter_mut().for_each(Table::settle);
    Some(out)
}

impl Reply {
    fn table(&mut self, fields: Option<Vec<Field>>) -> usize {
        let named = fields.is_some();
        self.tables.push(Table { fields: fields.unwrap_or_default(), named, rows: Vec::new() });
        self.tables.len() - 1
    }

    #[must_use]
    pub fn decoded(mut self) -> Option<Decoded> {
        let mut out = Decoded::default();
        for Message { tag, body, table } in self.messages {
            match tag {
                b'C' | b's' => {
                    let command = (tag == b'C').then(|| Bytes(&body).cstr()).flatten();
                    let table = table.map(|at| &mut self.tables[at]);
                    out.unnamed |= table.as_ref().is_some_and(|table| !table.named);
                    let set = table.map(Table::result).unwrap_or_default();
                    out.results.push(ResultSet { command, ..set });
                }
                b'E' => out.error = Some(db_error(error_fields(&body)?)),
                _ => {}
            }
        }
        Some(out)
    }
}

impl Table {
    /// Drops a description that does not fit the rows, and finds the format of the cells.
    fn settle(&mut self) {
        let width = self.rows.first().map_or(self.fields.len(), Vec::len);
        if !self.named || self.rows.iter().any(|row| row.len() != self.fields.len()) {
            self.named = false;
            self.fields = vec![Field { name: String::new(), oid: 0, binary: Some(false) }; width];
        }
        // A driver asks for one format in all columns, so one cell that is no text shows it.
        let is_text = |(f, cell): (&Field, &Option<Vec<u8>>)| {
            f.binary.is_some() || cell.as_deref().is_none_or(|cell| fits_text(f.oid, cell))
        };
        let binary = !self.rows.iter().all(|row| self.fields.iter().zip(row).all(is_text));
        self.fields.iter_mut().for_each(|f| f.binary = f.binary.or(Some(binary)));
    }

    #[must_use]
    pub fn columns(&self) -> Vec<Column> {
        let column = |(at, f): (usize, &Field)| Column {
            name: if self.named { f.name.clone() } else { format!("column{}", at + 1) },
            origin: String::new(),
            text: !matches!(f.class(), Class::Number | Class::Date | Class::Plain) || f.oid == BOOL,
        };
        self.fields.iter().enumerate().map(column).collect()
    }

    fn result(&mut self) -> ResultSet {
        let columns = Some(self.columns());
        let value =
            |(f, cell): (&Field, Option<Vec<u8>>)| cell.map_or(Value::Null, |cell| f.value(&cell));
        let rows = std::mem::take(&mut self.rows).into_iter();
        let rows = rows.map(|row| self.fields.iter().zip(row).map(value).collect()).collect();
        ResultSet { columns, rows, ..ResultSet::default() }
    }
}

#[must_use]
pub fn fields(body: &[u8], statement: bool) -> Option<Vec<Field>> {
    let mut b = Bytes(body);
    let count = b.be_u16()?;
    let field = |_| {
        let name = b.cstr()?;
        b.take(6)?;
        let oid = u32::from_be_bytes(b.array()?);
        b.take(6)?;
        let binary = b.be_u16()? == 1;
        Some(Field { name, oid, binary: (!statement || binary).then_some(binary) })
    };
    (0..count).map(field).collect()
}

/// A row description with other names. Its other parts stay.
pub fn renamed(body: &[u8], mut name: impl FnMut(&str) -> String) -> Option<Vec<u8>> {
    let mut b = Bytes(body);
    let mut out = body.get(..2)?.to_vec();
    for _ in 0..b.be_u16()? {
        out.extend([name(&b.cstr()?).as_bytes(), b"\0"].concat());
        out.extend(b.take(18)?);
    }
    Some(out)
}

/// The first row description in `wire`. A prepared statement is described once, and its later
/// runs have rows with no description.
#[must_use]
pub fn description(wire: &[u8]) -> Option<Vec<Field>> {
    let (mut b, mut statement) = (Bytes(wire), false);
    loop {
        match message(&mut b)? {
            (b'T', body) => return fields(body, statement),
            (tag, _) => statement |= tag == b't',
        }
    }
}

fn cells(body: &[u8]) -> Option<Cells> {
    let mut b = Bytes(body);
    (0..b.be_u16()?).map(|_| sized(&mut b).ok().map(|cell| cell.map(<[u8]>::to_vec))).collect()
}

/// Bytes after their length, or `None` for a NULL. An error means that the bytes end early.
fn sized<'a>(b: &mut Bytes<'a>) -> Result<Option<&'a [u8]>, ()> {
    match b.be_i32().ok_or(())? {
        -1 => Ok(None),
        len => usize::try_from(len).ok().and_then(|len| b.take(len)).map(Some).ok_or(()),
    }
}

/// The parts of an error or a notice, each with its type byte.
#[must_use]
pub fn error_fields(body: &[u8]) -> Option<Vec<(u8, String)>> {
    let (mut b, mut out) = (Bytes(body), Vec::new());
    loop {
        match b.u8()? {
            0 => return Some(out),
            kind => out.push((kind, b.cstr()?)),
        }
    }
}

fn db_error(fields: Vec<(u8, String)>) -> DbError {
    let mut out = DbError::default();
    for (kind, text) in fields {
        match kind {
            b'C' => out.code = text,
            b'M' => out.message = text,
            b'D' => out.detail = Some(text),
            _ => {}
        }
    }
    out
}

impl Field {
    #[must_use]
    pub fn class(&self) -> Class {
        match self.oid {
            oid if NUMBERS.contains(&oid) => Class::Number,
            oid if DATES.contains(&oid) => Class::Date,
            oid if PLAIN.contains(&oid) => Class::Plain,
            UUID => Class::Uuid,
            BYTEA => Class::Bytes,
            650 | 869 if self.is_binary() => Class::Network,
            _ => Class::Text,
        }
    }

    fn is_binary(&self) -> bool {
        self.binary == Some(true)
    }

    fn value(&self, cell: &[u8]) -> Value {
        if holds_fields(self.oid, cell) {
            return format!("<composite value, {} bytes>", cell.len()).into();
        }
        if self.is_binary() {
            return from_binary(self.oid, cell).unwrap_or_else(|| readable(cell));
        }
        from_text(self.oid, cell)
    }

    /// The text form of a cell, for a writer that changes its value.
    #[must_use]
    pub fn text(&self, cell: &[u8]) -> Option<String> {
        if !self.is_binary() {
            let text = plain_text(cell)?;
            let text = if self.oid == BYTEA { text.trim_start_matches("\\x") } else { text };
            return Some(text.to_owned());
        }
        match self.oid {
            BYTEA => Some(hex::encode(cell)),
            JSONB => plain_text(cell.get(1..)?).map(str::to_owned),
            _ if self.class() == Class::Text => plain_text(cell).map(str::to_owned),
            oid => match from_binary(oid, cell)? {
                Value::String(text) => Some(text),
                value => Some(value.to_string()),
            },
        }
    }

    /// The cell for a `text` that a writer put in the place of an old one.
    #[must_use]
    pub fn cell(&self, text: &str) -> Option<Vec<u8>> {
        if !self.is_binary() {
            let hex = (self.oid == BYTEA).then(|| format!("\\x{}", hex::encode(text)));
            return Some(hex.unwrap_or_else(|| text.to_owned()).into_bytes());
        }
        Some(match self.oid {
            20 => text.parse::<i64>().ok()?.to_be_bytes().to_vec(),
            21 => text.parse::<i16>().ok()?.to_be_bytes().to_vec(),
            23 => text.parse::<i32>().ok()?.to_be_bytes().to_vec(),
            26 => text.parse::<u32>().ok()?.to_be_bytes().to_vec(),
            700 => text.parse::<f32>().ok()?.to_be_bytes().to_vec(),
            701 => text.parse::<f64>().ok()?.to_be_bytes().to_vec(),
            // One digit, weight 0, no sign, no fraction: 1.
            NUMERIC => vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
            // Zero is 2000-01-01, which is the only date that a writer puts.
            1082 => vec![0; 4],
            1114 | 1184 => vec![0; 8],
            UUID => parse_uuid(text)?.to_vec(),
            JSONB => [b"\x01", text.as_bytes()].concat(),
            _ => text.as_bytes().to_vec(),
        })
    }

    #[must_use]
    pub fn is_array(&self) -> bool {
        is_array(self.oid)
    }

    /// An array with each item changed by `edit`. `None` when it cannot be read, or `edit` gives up.
    pub fn edit_items(&self, cell: &[u8], edit: Edit) -> Option<Vec<u8>> {
        let (_, oid) = ARRAYS.iter().find(|(array, _)| *array == self.oid)?;
        let item = Self { oid: *oid, ..self.clone() };
        if self.is_binary() {
            edit_binary_items(&item, cell, edit)
        } else {
            edit_text_items(&item, plain_text(cell)?, edit)
        }
    }
}

/// Gives the new bytes of one item.
pub type Edit<'a> = &'a mut dyn FnMut(&Field, &[u8]) -> Option<Vec<u8>>;

fn edit_binary_items(item: &Field, cell: &[u8], edit: Edit) -> Option<Vec<u8>> {
    let mut b = Bytes(cell);
    let dimensions = usize::try_from(b.be_i32()?).ok().filter(|n| *n <= MAX_ARRAY_DIMENSIONS)?;
    b.be_i32()?;
    let item = Field { oid: u32::from_be_bytes(b.array()?), ..item.clone() };
    b.take(dimensions * 8)?;
    let mut out = cell[..12 + dimensions * 8].to_vec();
    while !b.0.is_empty() {
        let new = sized(&mut b).ok()?.map(|old| edit(&item, old).ok_or(())).transpose().ok()?;
        let len = new.as_ref().map_or(Some(-1), |new| i32::try_from(new.len()).ok())?;
        out.extend(len.to_be_bytes());
        out.extend(new.unwrap_or_default());
    }
    Some(out)
}

/// `{a,"b c",NULL,{d}}`.
fn edit_text_items(item: &Field, array: &str, edit: Edit) -> Option<Vec<u8>> {
    let mut new = |text: &str| String::from_utf8(edit(item, text.as_bytes())?).ok();
    let quoted = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
    let (mut out, mut rest) = (String::new(), array);
    while let Some(c) = rest.chars().next() {
        if matches!(c, '{' | '}' | ',') {
            out.push(c);
            rest = &rest[1..];
        } else if let Some(inner) = rest.strip_prefix('"') {
            let (value, after) = quoted_item(inner)?;
            out += &quoted(&new(&value)?);
            rest = after;
        } else {
            let (value, after) = rest.split_at(rest.find([',', '}']).unwrap_or(rest.len()));
            let new = if value == "NULL" { value.to_owned() } else { new(value)? };
            // A new value of another shape can need quotes.
            let bare = !new.contains([',', '{', '}', '"', '\\', ' ']);
            out += &if bare { new } else { quoted(&new) };
            rest = after;
        }
    }
    Some(out.into_bytes())
}

/// The value after an opening quote, and the text behind its closing one.
fn quoted_item(text: &str) -> Option<(String, &str)> {
    let (mut value, mut chars) = (String::new(), text.char_indices());
    loop {
        match chars.next()? {
            (_, '\\') => value.push(chars.next()?.1),
            (at, '"') => return Some((value, &text[at + 1..])),
            (_, c) => value.push(c),
        }
    }
}
