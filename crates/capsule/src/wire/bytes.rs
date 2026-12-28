//! A bounds-checked reader, and the text forms that the database formats share.

use serde_json::{Number, Value};
use time::{Date, Duration};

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

    pub fn le_i32(&mut self) -> Option<i32> {
        self.array().map(i32::from_le_bytes)
    }

    /// The bytes up to a NUL, which is consumed.
    pub fn until_nul(&mut self) -> Option<&'a [u8]> {
        let end = self.0.iter().position(|b| *b == 0)?;
        let bytes = self.take(end)?;
        self.take(1).map(|_| bytes)
    }

    pub fn cstr(&mut self) -> Option<String> {
        self.until_nul().map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// `bytes` as text without control characters, which a binary value almost always has.
#[must_use]
pub fn plain_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let binary = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    (!text.contains(binary)).then_some(text)
}

/// Bytes with no known type: text when it is printable, else hex.
#[must_use]
pub fn readable(bytes: &[u8]) -> Value {
    plain_text(bytes).map_or_else(|| format!("0x{}", hex(bytes)).into(), Into::into)
}

/// `text` as a JSON number, or as a string when JSON has no such number (`NaN`).
pub fn number(text: &str) -> Value {
    text.parse::<Number>().map_or_else(|_| text.into(), Value::Number)
}

pub fn float(value: f64) -> Value {
    Number::from_f64(value).map_or_else(|| value.to_string().into(), Value::Number)
}

#[must_use]
pub fn json_or_text(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| text.into())
}

/// `2026-01-05`, `days` after the first day of `year`.
pub(super) fn date(year: i32, days: i64) -> Option<String> {
    let first = Date::from_ordinal_date(year, 1).ok()?;
    first.checked_add(Duration::days(days)).map(|date| date.to_string())
}

/// `10:00:00.25` from microseconds after midnight.
pub(super) fn clock(micros: u64) -> String {
    let (secs, fraction) = (micros / 1_000_000, micros % 1_000_000);
    let text = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if fraction == 0 {
        return text;
    }
    format!("{text}.{fraction:06}").trim_end_matches('0').to_owned()
}

/// An integer with `scale` fraction digits: `-1250` at scale 2 is `-12.50`.
pub(super) fn decimal(negative: bool, magnitude: u128, scale: usize) -> String {
    let digits = format!("{magnitude:0>width$}", width = scale + 1);
    let (int, frac) = digits.split_at(digits.len() - scale);
    let sign = if negative { "-" } else { "" };
    if frac.is_empty() { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
}

#[must_use]
pub fn parse_uuid(text: &str) -> Option<Vec<u8>> {
    let hex = text.replace('-', "");
    hex::decode(hex).ok().filter(|bytes| bytes.len() == 16)
}

/// A UUID from 16 bytes in text order.
#[must_use]
pub fn uuid(bytes: &[u8]) -> Option<String> {
    let hex = hex(bytes);
    let part = |from: usize, to: usize| hex.get(from..to);
    let parts = [part(0, 8)?, part(8, 12)?, part(12, 16)?, part(16, 20)?, part(20, 32)?];
    (bytes.len() == 16).then(|| parts.join("-"))
}
