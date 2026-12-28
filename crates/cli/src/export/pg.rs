//! Postgres reply bytes with synthetic values. Each cell keeps its type, its format, and its NULL.
//! A cell that this module cannot read stops the export.

use anyhow::{Context, Result, bail};
use reproit_proxy::{Backend, PgFrame, encode_msg};

use super::scrubber::Scrubber;
use crate::show::bytes::{Bytes, Column, uuid};
use crate::show::mask::{Holds, Statement};
use crate::show::masker::Masker;
use crate::show::pg::{Field, cells, fields, fits_text, frames, from_binary};
use crate::show::tokens::{Part, parts};

const BOOL: u32 = 16;
const BYTEA: u32 = 17;
const UUID: u32 = 2950;
const JSONB: u32 = 3802;
const NUMERIC: u32 = 1700;
const INTEGERS: [u32; 4] = [20, 21, 23, 26];
const FLOATS: [u32; 2] = [700, 701];
/// Date, time, timestamps, interval, `money`, and the internal IDs of rows.
const PLAIN: [u32; 11] = [BOOL, 1082, 1083, 1114, 1184, 1186, 1266, 790, 27, 28, 29];
const DATES: [u32; 3] = [1082, 1114, 1184];
const NETWORK: [u32; 2] = [869, 650];
/// Array types with the type of their items.
const ARRAYS: [(u32, u32); 19] = [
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
];
/// What a server says about itself at startup. The other parameters can name a person or a host.
const PARAMETERS: [&str; 10] = [
    "server_version",
    "server_encoding",
    "client_encoding",
    "DateStyle",
    "IntervalStyle",
    "integer_datetimes",
    "standard_conforming_strings",
    "is_superuser",
    "in_hot_standby",
    "default_transaction_read_only",
];

/// What the statement of a reply says about its cells.
pub struct Source<'a> {
    pub sql: &'a str,
    pub mysql: bool,
    pub catalog: bool,
}

impl Source<'_> {
    /// The name of a column in the reply. `MySQL` names a column with no alias after its text, so
    /// the name can be a value: `SELECT 'Ann'` has the column `Ann`.
    pub fn column(&self, s: &mut Scrubber, name: &str) -> String {
        let all = parts(self.sql, self.mysql);
        let literal = |part: &Part| matches!(part, Part::Literal | Part::Comment);
        let value = all.iter().filter(|(part, ..)| literal(part)).any(|(_, from, to)| {
            let text = &self.sql[*from..*to];
            let text = text.trim_matches(|c: char| c.is_whitespace() || "'\"$".contains(c));
            text.eq_ignore_ascii_case(name.trim())
        });
        if name == "?column?" || !value && s.is_name(name) {
            s.schema_name(name);
            return name.to_owned();
        }
        let quoted = |part: &Part, text: &str| {
            *part == Part::Quoted && text.get(1..text.len() - 1) == Some(name)
        };
        // A quoted alias can be any text. It stays as the SQL keeps it, or becomes what the SQL
        // gets, so that a driver finds the column by its name.
        if !value && all.iter().any(|(part, from, to)| quoted(part, &self.sql[*from..*to])) {
            let plain = s.is_name(&name.replace(' ', "_"));
            return if plain { name.to_owned() } else { s.opaque(name) };
        }
        let code = !value
            && all
                .iter()
                .any(|(part, from, _)| !literal(part) && self.sql[*from..].starts_with(name));
        if code { s.sql(name, self.mysql).0 } else { s.opaque(name) }
    }

    /// Whether each column can hold a private number, also behind an alias.
    pub fn private(&self, columns: &[Column], unnamed: bool, s: &Scrubber) -> Vec<bool> {
        let masker = Masker::new(&s.redactor, std::collections::BTreeSet::new());
        let statement = Statement::read(self.sql, self.mysql, &masker);
        let holds = statement.secret_columns(columns, unnamed, &masker);
        let counts = |name: &str| s.redactor.blocks(name) && !s.is_private(name);
        holds.iter().zip(columns).map(|(h, c)| *h != Holds::Data && !counts(&c.name)).collect()
    }
}

/// The columns of the rows that follow, with whether each is private.
struct Rows {
    fields: Vec<Field>,
    private: Vec<bool>,
    binary: bool,
}

/// # Errors
/// The reply holds bytes that cannot be read, so they cannot be made safe.
pub fn reply(
    s: &mut Scrubber,
    wire: &[u8],
    source: &Source,
    known: Option<&[Field]>,
) -> Result<Vec<u8>> {
    let frames = frames(wire).context("the Postgres reply cannot be read")?;
    let (mut out, mut statement) = (Vec::new(), false);
    let mut described: Option<Vec<Field>> = None;
    let mut rows: Option<Rows> = None;
    for (at, PgFrame { tag, body }) in frames.iter().enumerate() {
        let body = match tag {
            b't' => {
                statement = true;
                body.clone()
            }
            b'T' => {
                described = fields(body, std::mem::take(&mut statement));
                rows = None;
                description(s, source, body).context("a row description cannot be read")?
            }
            b'D' => {
                if rows.is_none() {
                    let fields = described.as_deref().or(known);
                    rows = Some(group(s, source, fields, &frames[at..])?);
                }
                let cells = cells(body).context("a row cannot be read")?;
                let new = rows.as_ref().map(|rows| row(s, source, rows, cells));
                out.extend(Backend::data_row(&new.transpose()?.unwrap_or_default()));
                continue;
            }
            b'E' | b'N' => error(s, body).context("an error message cannot be read")?,
            b'S' => parameter(body).context("a parameter cannot be read")?,
            b'K' => [1u32.to_be_bytes(), 1u32.to_be_bytes()].concat(),
            b'C' => {
                rows = None;
                body.clone()
            }
            b'Z' | b's' | b'n' | b'I' | b'1' | b'2' | b'3' => {
                rows = rows.filter(|_| *tag != b's');
                body.clone()
            }
            b'A' => [&1u32.to_be_bytes()[..], b"channel\0\0"].concat(),
            tag => bail!("a Postgres message of type {:?} is not supported", char::from(*tag)),
        };
        out.extend(encode_msg(*tag, &body));
    }
    Ok(out)
}

fn description(s: &mut Scrubber, source: &Source, body: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bytes(body);
    let count = b.be_u16()?;
    let mut out = count.to_be_bytes().to_vec();
    for _ in 0..count {
        let name = b.cstr()?;
        out.extend(source.column(s, &name).as_bytes());
        out.push(0);
        out.extend(b.take(18)?);
    }
    Some(out)
}

/// The columns of the rows at the start of `frames`. Without a description the format of the
/// cells is not known, and then all of them must read as text.
fn group(
    s: &Scrubber,
    source: &Source,
    fields: Option<&[Field]>,
    frames: &[PgFrame],
) -> Result<Rows> {
    let raw = frames.iter().take_while(|f| f.tag == b'D').map(|f| cells(&f.body));
    let raw = raw.collect::<Option<Vec<_>>>().context("a row cannot be read")?;
    let width = raw.first().map_or(0, Vec::len);
    let usable = fields.filter(|f| raw.iter().all(|row| row.len() == f.len()));
    let unnamed = usable.is_none();
    let fields = usable.map_or_else(
        || vec![Field { name: String::new(), oid: 0, binary: Some(false) }; width],
        <[Field]>::to_vec,
    );
    let text = |(f, cell): (&Field, &Option<Vec<u8>>)| {
        f.binary.is_some() || cell.as_deref().is_none_or(|cell| fits_text(f.oid, cell))
    };
    let binary = !raw.iter().all(|row| fields.iter().zip(row).all(text));
    let column = |f: &Field| Column { name: f.name.clone(), origin: String::new(), text: true };
    let columns: Vec<Column> = fields.iter().map(column).collect();
    let private = source.private(&columns, unnamed, s);
    Ok(Rows { fields, private, binary })
}

fn row(
    s: &mut Scrubber,
    source: &Source,
    rows: &Rows,
    cells: Vec<Option<Vec<u8>>>,
) -> Result<Vec<Option<Vec<u8>>>> {
    let columns = rows.fields.iter().zip(&rows.private).zip(cells);
    let cell = |((field, private), cell): ((&Field, &bool), Option<Vec<u8>>)| {
        let Some(cell) = cell else { return Ok(None) };
        let is_binary = field.binary.unwrap_or(rows.binary);
        let cx = Cell { name: &field.name, private: *private, catalog: source.catalog };
        let new = if is_binary {
            binary(s, &cx, field.oid, &cell)
        } else {
            text(s, &cx, field.oid, &cell)
        };
        let what = || format!("column {:?} has a type that cannot be made safe", field.name);
        new.with_context(what).map(Some)
    };
    columns.map(cell).collect()
}

struct Cell<'a> {
    name: &'a str,
    private: bool,
    catalog: bool,
}

/// `cell` as text without control characters, which a binary value almost always has.
pub fn plain_text(cell: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(cell).ok()?;
    let binary = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    (!text.contains(binary)).then_some(text)
}

fn text(s: &mut Scrubber, cx: &Cell, oid: u32, cell: &[u8]) -> Option<Vec<u8>> {
    let text = plain_text(cell)?;
    if s.keeps_column(cx.name) {
        s.keep_value(cx.name, text);
        return Some(cell.to_vec());
    }
    let number = oid == NUMERIC || INTEGERS.contains(&oid) || FLOATS.contains(&oid);
    let new = if number {
        s.number(text, cx.private, true).unwrap_or_else(|| text.to_owned())
    } else if DATES.contains(&oid) && cx.private {
        format!("2000-01-01{}", text.get(10..).unwrap_or_default())
    } else if PLAIN.contains(&oid) {
        text.to_owned()
    } else if oid == BYTEA {
        format!("\\x{}", hex(s.opaque(text).as_bytes()))
    } else if let Some((_, item)) = ARRAYS.iter().find(|(array, _)| *array == oid) {
        array_text(s, cx, *item, text)?
    } else if cx.catalog {
        s.pg_catalog_cell(cx.name, text, cx.private)
    } else {
        s.value(cx.name, text, cx.private)
    };
    Some(new.into_bytes())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |out, b| format!("{out}{b:02x}"))
}

fn quoted_item(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `{a,"b c",NULL,{d}}` with each item changed.
fn array_text(s: &mut Scrubber, cx: &Cell, item: u32, array: &str) -> Option<String> {
    let (mut out, mut rest) = (String::new(), array);
    while let Some(c) = rest.chars().next() {
        if matches!(c, '{' | '}' | ',') {
            out.push(c);
            rest = &rest[1..];
        } else if let Some(quoted) = rest.strip_prefix('"') {
            let (mut value, mut end, mut escaped) = (String::new(), None, false);
            for (at, c) in quoted.char_indices() {
                match c {
                    _ if escaped => {
                        value.push(c);
                        escaped = false;
                    }
                    '\\' => escaped = true,
                    '"' => {
                        end = Some(at);
                        break;
                    }
                    _ => value.push(c),
                }
            }
            let new = String::from_utf8(text(s, cx, item, value.as_bytes())?).ok()?;
            out += &quoted_item(&new);
            rest = &quoted[end? + 1..];
        } else {
            let (value, after) = rest.split_at(rest.find([',', '}']).unwrap_or(rest.len()));
            let new = if value == "NULL" {
                value.to_owned()
            } else {
                String::from_utf8(text(s, cx, item, value.as_bytes())?).ok()?
            };
            // A synthetic value of another shape can need quotes.
            let bare = !new.contains([',', '{', '}', '"', '\\', ' ']);
            out += &if bare { new } else { quoted_item(&new) };
            rest = after;
        }
    }
    Some(out)
}

fn binary(s: &mut Scrubber, cx: &Cell, oid: u32, cell: &[u8]) -> Option<Vec<u8>> {
    let kept = s.keeps_column(cx.name);
    if INTEGERS.contains(&oid) || FLOATS.contains(&oid) || oid == NUMERIC {
        let number = from_binary(oid, cell)?;
        let old = number.as_str().map_or_else(|| number.to_string(), str::to_owned);
        if kept {
            s.keep_value(cx.name, &old);
            return Some(cell.to_vec());
        }
        let new = s.number(&old, cx.private, true).unwrap_or_else(|| old.clone());
        return if new == old { Some(cell.to_vec()) } else { encode_number(oid, &new) };
    }
    if PLAIN.contains(&oid) {
        let private = cx.private && !kept && DATES.contains(&oid);
        return Some(if private { vec![0; cell.len()] } else { cell.to_vec() });
    }
    if kept && !ARRAYS.iter().any(|(array, _)| *array == oid) {
        let text = if oid == UUID { uuid(cell) } else { plain_text(cell).map(str::to_owned) };
        s.keep_value(cx.name, &text.unwrap_or_default());
        return Some(cell.to_vec());
    }
    match oid {
        UUID => parse_uuid(&s.text(cx.name, &uuid(cell)?)),
        JSONB => {
            let (version, json) = cell.split_first()?;
            Some([&[*version], &text(s, cx, 114, json)?[..]].concat())
        }
        BYTEA => Some(s.opaque(&hex(cell)).into_bytes()),
        _ if NETWORK.contains(&oid) => {
            // Family, prefix, kind, and length, then the address: a documentation address.
            let (head, address) = cell.split_at_checked(4)?;
            let new: &[u8] =
                if address.len() == 4 { &[192, 0, 2, 1] } else { &[0x20, 1, 0x0D, 0xB8] };
            let fill = std::iter::repeat_n(0, address.len().saturating_sub(4));
            Some(head.iter().chain(new).copied().chain(fill).collect())
        }
        _ if ARRAYS.iter().any(|(array, _)| *array == oid) => array_binary(s, cx, cell),
        _ => text(s, cx, oid, cell),
    }
}

fn array_binary(s: &mut Scrubber, cx: &Cell, cell: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bytes(cell);
    let dimensions = usize::try_from(b.be_i32()?).ok().filter(|n| *n <= 6)?;
    b.be_i32()?;
    let item = u32::from_be_bytes(b.array()?);
    b.take(dimensions * 8)?;
    let mut out = cell[..12 + dimensions * 8].to_vec();
    while !b.0.is_empty() {
        let len = b.be_i32()?;
        if len == -1 {
            out.extend(len.to_be_bytes());
            continue;
        }
        let new = binary(s, cx, item, b.take(usize::try_from(len).ok()?)?)?;
        out.extend(i32::try_from(new.len()).ok()?.to_be_bytes());
        out.extend(new);
    }
    Some(out)
}

pub fn parse_uuid(text: &str) -> Option<Vec<u8>> {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    let byte = |at: usize| u8::from_str_radix(hex.get(at * 2..at * 2 + 2)?, 16).ok();
    (0..16).map(byte).collect()
}

fn encode_number(oid: u32, text: &str) -> Option<Vec<u8>> {
    Some(match oid {
        20 => text.parse::<i64>().ok()?.to_be_bytes().to_vec(),
        21 => text.parse::<i16>().ok()?.to_be_bytes().to_vec(),
        23 => text.parse::<i32>().ok()?.to_be_bytes().to_vec(),
        26 => text.parse::<u32>().ok()?.to_be_bytes().to_vec(),
        700 => 1f32.to_be_bytes().to_vec(),
        701 => 1f64.to_be_bytes().to_vec(),
        // One digit, weight 0, no sign, no fraction: 1.
        NUMERIC => vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
        _ => return None,
    })
}

/// An error keeps its code, its place in the server, and the names of the schema in it.
fn error(s: &mut Scrubber, body: &[u8]) -> Option<Vec<u8>> {
    let (mut b, mut out) = (Bytes(body), Vec::new());
    let mut code = String::new();
    loop {
        let kind = b.u8()?;
        out.push(kind);
        if kind == 0 {
            return Some(out);
        }
        let text = b.cstr()?;
        let new = match kind {
            b'C' => {
                code.clone_from(&text);
                text
            }
            b'S' | b'V' | b'F' | b'L' | b'R' | b'P' | b'p' => text,
            b's' | b't' | b'c' | b'd' | b'n' => {
                s.sql(&format!("\"{text}\""), false).0.replace('"', "")
            }
            b'M' => s.server_message(&text, code.starts_with("42") || code.starts_with("23")),
            _ => s.opaque(&text),
        };
        out.extend(new.as_bytes());
        out.push(0);
    }
}

fn parameter(body: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bytes(body);
    let (name, value) = (b.cstr()?, b.cstr()?);
    let value = match name.as_str() {
        "server_version" => value.split(' ').next().unwrap_or_default(),
        "TimeZone" => "UTC",
        known if PARAMETERS.contains(&known) => &value,
        _ => "app",
    };
    Some([name.as_bytes(), b"\0", value.as_bytes(), b"\0"].concat())
}

impl Scrubber {
    /// The message of a database error. Only the text of a schema error, whose quotes hold names,
    /// is known to hold no value outside its quotes.
    pub fn server_message(&mut self, text: &str, schema: bool) -> String {
        let mut parts = text.split('"');
        let first = parts.next().unwrap_or_default();
        let words = first.chars().all(|c| c.is_ascii_alphabetic() || c == ' ');
        if !schema || !words || !text.matches('"').count().is_multiple_of(2) {
            return self.opaque(text);
        }
        let mut out = first.to_owned();
        for (at, part) in parts.enumerate() {
            let plain = if at % 2 == 0 {
                // `Customer "Ann" already exists` is a message of the app, and names no table.
                self.is_name(part) && self.is_schema(part)
            } else {
                part.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
            };
            out.push('"');
            out += &if plain { part.to_owned() } else { self.opaque(part) };
        }
        out
    }
}
