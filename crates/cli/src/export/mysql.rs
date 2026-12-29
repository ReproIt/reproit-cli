//! `MySQL` replies with synthetic values. Each packet keeps its number and its type.

use anyhow::{Context, Result};
use reproit_engine::wire::Column;
use reproit_engine::wire::mysql::{self, Part, Table};
use reproit_proxy::encode_packet;

use super::scrubber::Scrubber;
use super::sql::{Cell, Source};

const BAD: &str = "the MySQL reply cannot be read";

/// # Errors
/// The reply holds bytes that cannot be read, so they cannot be made safe.
pub fn reply(s: &mut Scrubber, wire: &[u8], source: &Source, execute: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if source.sql.is_empty() || !execute {
        for (at, (seq, payload)) in mysql::packets(wire).context(BAD)?.into_iter().enumerate() {
            let new = match payload.first() {
                _ if source.sql.is_empty() => greeting(payload),
                Some(0xFF) => error(s, payload),
                Some(0) if at == 0 => Some(payload.to_vec()),
                _ if mysql::is_eof(payload) => Some(payload.to_vec()),
                _ => definition(s, source, payload),
            };
            out.extend(encode_packet(seq, &new.context(BAD)?));
        }
        return Ok(out);
    }
    for part in mysql::read(wire).context(BAD)? {
        let table = match part {
            Part::Error((seq, payload)) => {
                out.extend(encode_packet(seq, &error(s, payload).context(BAD)?));
                continue;
            }
            Part::Ok((seq, payload)) => {
                out.extend(encode_packet(seq, &mysql::plain_ok(payload, is_count).context(BAD)?));
                continue;
            }
            Part::Table(table) => table,
        };
        rows(s, source, &table, &mut out).context(BAD)?;
    }
    Ok(out)
}

fn rows(s: &mut Scrubber, source: &Source, table: &Table, out: &mut Vec<u8>) -> Option<()> {
    let columns: Vec<Column> = table.fields.iter().map(|f| f.column.clone()).collect();
    let mut private = source.private(&columns, false, s);
    for (private, column) in private.iter_mut().zip(&columns) {
        *private |= s.is_private(&column.origin);
    }
    out.extend(encode_packet(table.count.0, table.count.1));
    for (seq, payload) in &table.columns {
        out.extend(encode_packet(*seq, &definition(s, source, payload)?));
    }
    out.extend(table.eof.iter().flat_map(|(seq, payload)| encode_packet(*seq, payload)));
    for (seq, cells) in &table.rows {
        let mut cells = cells.clone();
        for ((field, private), cell) in table.fields.iter().zip(&private).zip(&mut cells) {
            let Some(old) = cell else { continue };
            let text = field.text(table.binary, old);
            if s.keeps_cell(&field.column, Some(&text)) {
                continue;
            }
            let place = Cell { column: &field.column, class: field.class(), private: *private };
            let changed = s.cell(source, &place, &text);
            if changed != text {
                *cell = Some(field.cell(table.binary, &changed)?);
            }
        }
        out.extend(encode_packet(*seq, &table.row(&cells)));
    }
    let (seq, end) = table.end;
    out.extend(match end.first() {
        Some(0xFF) => encode_packet(seq, &error(s, end)?),
        _ if mysql::is_short_eof(end) => encode_packet(seq, end),
        // An OK packet can stand for the last EOF, and it is longer.
        _ => encode_packet(seq, &mysql::plain_ok(end, is_count)?),
    });
    Some(())
}

/// A column definition with the names that the SQL of the file has.
fn definition(s: &mut Scrubber, source: &Source, payload: &[u8]) -> Option<Vec<u8>> {
    mysql::renamed(payload, |at, text| match at {
        1 if !text.is_empty() => "db".to_owned(),
        0 | 1 => text.to_owned(),
        _ if text == "?" || text.is_empty() => text.to_owned(),
        _ => source.column(s, text),
    })
}

/// `Rows matched: 1  Changed: 1  Warnings: 0`, which drivers parse.
fn is_count(info: &str) -> bool {
    const WORDS: [&str; 6] =
        ["Rows", "matched:", "Changed:", "Warnings:", "Records:", "Duplicates:"];
    let known = ["Rows matched: ", "Records: "].iter().any(|start| info.starts_with(start));
    let count = |word: &str| word.bytes().all(|b| b.is_ascii_digit()) || WORDS.contains(&word);
    known && info.split_whitespace().all(count)
}

fn error(s: &mut Scrubber, payload: &[u8]) -> Option<Vec<u8>> {
    let (head, message) = mysql::error_message(payload)?;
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
