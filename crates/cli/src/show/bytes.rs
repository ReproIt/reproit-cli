//! A bounds-checked reader, and the parts that every database reply decoder shares.

use std::fmt::Write;

use serde_json::{Number, Value};
use time::{Date, Duration, OffsetDateTime};

/// Reads from the front. `None` means that the bytes ended early, and the decoder gives up.
pub struct Bytes<'a>(pub &'a [u8]);

impl<'a> Bytes<'a> {
    pub fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }

    pub fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(|b| b[0])
    }

    pub fn le_u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub fn le_u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn be_u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_be_bytes)
    }

    pub fn be_i32(&mut self) -> Option<i32> {
        self.array().map(i32::from_be_bytes)
    }

    /// Text up to a NUL, which is consumed.
    pub fn cstr(&mut self) -> Option<String> {
        let end = self.0.iter().position(|b| *b == 0)?;
        let text = String::from_utf8_lossy(self.take(end)?).into_owned();
        self.take(1).map(|_| text)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    /// The table column behind an alias, when the protocol names it.
    pub origin: String,
    /// False for numbers and dates, which cannot hold a token.
    pub text: bool,
}

/// One result of a statement: rows, or only what the statement did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResultSet {
    /// `None` when the statement returns no rows.
    pub columns: Option<Vec<Column>>,
    pub rows: Vec<Vec<Value>>,
    /// The Postgres command tag, such as `INSERT 0 1`.
    pub command: Option<String>,
    pub affected_rows: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
}

/// A decoded database reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decoded {
    pub results: Vec<ResultSet>,
    pub error: Option<DbError>,
    /// False when the reply did not name its columns, so nothing says which cell is a secret.
    pub unnamed: bool,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Bytes with no known type: text when it is printable, else hex.
pub fn readable(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text)
            if !text.contains(|c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
        {
            text.into()
        }
        _ => format!("0x{}", hex(bytes)).into(),
    }
}

/// `text` as a JSON number, or as a string when JSON has no such number (`NaN`).
pub fn number(text: &str) -> Value {
    text.parse::<Number>().map_or_else(|_| text.into(), Value::Number)
}

pub fn float(value: f64) -> Value {
    Number::from_f64(value).map_or_else(|| value.to_string().into(), Value::Number)
}

pub fn json_or_text(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| text.into())
}

/// `2026-01-05`, `days` after the first day of `year`.
pub fn date(year: i32, days: i64) -> Option<String> {
    let first = Date::from_ordinal_date(year, 1).ok()?;
    first.checked_add(Duration::days(days)).map(|date| date.to_string())
}

/// `10:00:00.25` from microseconds after midnight.
pub fn clock(micros: u64) -> String {
    let (secs, fraction) = (micros / 1_000_000, micros % 1_000_000);
    let text = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if fraction == 0 {
        return text;
    }
    format!("{text}.{fraction:06}").trim_end_matches('0').to_owned()
}

/// `2026-01-05 10:00:00.25` from microseconds after 2000-01-01.
pub fn timestamp(micros: i64) -> Option<String> {
    const EPOCH_MICROS: i128 = 946_684_800_000_000;
    let nanos = (i128::from(micros) + EPOCH_MICROS) * 1000;
    let at = OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    let (h, m, s, micro) = at.time().as_hms_micro();
    let secs = (u64::from(h) * 60 + u64::from(m)) * 60 + u64::from(s);
    Some(format!("{} {}", at.date(), clock(secs * 1_000_000 + u64::from(micro))))
}

/// An integer with `scale` fraction digits: `-1250` at scale 2 is `-12.50`.
pub fn decimal(negative: bool, magnitude: u128, scale: usize) -> String {
    let digits = format!("{magnitude:0>width$}", width = scale + 1);
    let (int, frac) = digits.split_at(digits.len() - scale);
    let sign = if negative { "-" } else { "" };
    if frac.is_empty() { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
}

/// A UUID from 16 bytes in text order.
pub fn uuid(bytes: &[u8]) -> Option<String> {
    let hex = hex(bytes);
    let part = |from: usize, to: usize| hex.get(from..to);
    let parts = [part(0, 8)?, part(8, 12)?, part(12, 16)?, part(16, 20)?, part(20, 32)?];
    (bytes.len() == 16).then(|| parts.join("-"))
}
