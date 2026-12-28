//! Postgres replies with synthetic values.

use anyhow::{Context, Result, bail};
use reproit_engine::wire::bytes::Bytes;
use reproit_engine::wire::pg::{self, Field, Message};
use reproit_engine::wire::{Class, Column};
use reproit_proxy::{Backend, encode_msg};
use reproit_record::Protocol;

use super::scrubber::Scrubber;
use super::sql::{Cell, Source};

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

/// # Errors
/// The reply holds bytes that cannot be read, so they cannot be made safe.
pub fn reply(
    s: &mut Scrubber,
    wire: &[u8],
    source: &Source,
    known: Option<&[Field]>,
) -> Result<Vec<u8>> {
    let reply = pg::read(wire, known).context("the Postgres reply cannot be read")?;
    let mut tables = Vec::new();
    for table in reply.tables {
        let columns = table.columns();
        let private = source.private(&columns, !table.named, s);
        tables.push((table.fields, columns, private, table.rows.into_iter()));
    }
    let mut out = Vec::new();
    for Message { tag, body, table } in reply.messages {
        let body = match tag {
            b'T' => pg::renamed(&body, |name| source.column(s, name))
                .context("a row description cannot be read")?,
            b'D' => {
                let (fields, columns, private, rows) =
                    table.and_then(|at| tables.get_mut(at)).context("a row has no table")?;
                let mut cells = rows.next().context("a row has no cells")?;
                for (at, cell) in cells.iter_mut().enumerate() {
                    let (field, column) = (&fields[at], &columns[at]);
                    let Some(old) = cell else { continue };
                    let new = new_cell(s, source, (field, column, private[at]), old);
                    *cell = Some(new.with_context(|| {
                        format!("column {:?} has a type that cannot be made safe", field.name)
                    })?);
                }
                out.extend(Backend::data_row(&cells));
                continue;
            }
            b'E' | b'N' => error(s, &body).context("an error message cannot be read")?,
            b'S' => parameter(&body).context("a parameter cannot be read")?,
            b'K' => [1u32.to_be_bytes(), 1u32.to_be_bytes()].concat(),
            b't' | b'C' | b'Z' | b's' | b'n' | b'I' | b'1' | b'2' | b'3' => body,
            b'A' => [&1u32.to_be_bytes()[..], b"channel\0\0"].concat(),
            tag => bail!("a Postgres message of type {:?} is not supported", char::from(tag)),
        };
        out.extend(encode_msg(tag, &body));
    }
    Ok(out)
}

fn new_cell(
    s: &mut Scrubber,
    source: &Source,
    (field, column, private): (&Field, &Column, bool),
    old: &[u8],
) -> Option<Vec<u8>> {
    if field.is_array() {
        let edit =
            &mut |item: &Field, old: &[u8]| new_cell(s, source, (item, column, private), old);
        return field.edit_items(old, edit);
    }
    let (class, text) = (field.class(), field.text(old));
    if s.keeps_cell(column, text.as_deref()) {
        return Some(old.to_vec());
    }
    match class {
        // Family, prefix, kind, and length, then the address: a documentation address.
        Class::Network => {
            let (head, address) = old.split_at_checked(4)?;
            let new: &[u8] =
                if address.len() == 4 { &[192, 0, 2, 1] } else { &[0x20, 1, 0x0D, 0xB8] };
            let fill = std::iter::repeat_n(0, address.len().saturating_sub(4));
            return Some(head.iter().chain(new).copied().chain(fill).collect());
        }
        Class::Plain => return Some(old.to_vec()),
        Class::Date if !private => return Some(old.to_vec()),
        _ => {}
    }
    let text = text?;
    let new = s.cell(source, &Cell { column, class, private }, &text);
    if new == text { Some(old.to_vec()) } else { field.cell(&new) }
}

/// An error keeps its code, its place in the server, and the names of the schema in it.
fn error(s: &mut Scrubber, body: &[u8]) -> Option<Vec<u8>> {
    let fields = pg::error_fields(body)?;
    let schema = |(kind, code): &(u8, String)| {
        *kind == b'C' && (code.starts_with("42") || code.starts_with("23"))
    };
    let schema = fields.iter().any(schema);
    let mut out = Vec::new();
    for (kind, text) in fields {
        let new = match kind {
            b'C' | b'S' | b'V' | b'F' | b'L' | b'R' | b'P' | b'p' => text,
            b's' | b't' | b'c' | b'd' | b'n' => {
                s.sql(&format!("\"{text}\""), Protocol::Postgres).0.replace('"', "")
            }
            b'M' => s.server_message(&text, schema),
            _ => s.opaque(&text),
        };
        out.extend([&[kind], new.as_bytes(), &[0]].concat());
    }
    out.push(0);
    Some(out)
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
