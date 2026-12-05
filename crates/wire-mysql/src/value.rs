//! The one codec between a MySQL value and the JSON of a capture. JSON has
//! numbers as numbers, DECIMAL as exact text, text and dates and times as
//! MySQL writes them, and other bytes as `\x` hex. The text protocol form
//! is the center: the binary form and the JSON both convert through it.

use serde_json::{Value, json};

use crate::column::{Column, ColumnType, UNSIGNED_FLAG};
use crate::protocol::Reader;

type Res<T> = Result<T, String>;

/// The form of the values of a column.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// The type of `SELECT NULL`: each value is NULL.
    Null,
    /// An integer of a width in bytes, with no sign if `true`.
    Int(u8, bool),
    Float,
    Double,
    Decimal,
    Text,
    Bytes,
    Date,
    DateTime,
    Time,
}

impl Kind {
    fn of(column: &Column) -> Kind {
        use ColumnType as T;
        let unsigned = column.flags & UNSIGNED_FLAG != 0;
        match column.column_type {
            T::Null => Kind::Null,
            T::Tiny => Kind::Int(1, unsigned),
            T::Short => Kind::Int(2, unsigned),
            T::Long | T::Int24 => Kind::Int(4, unsigned),
            T::LongLong => Kind::Int(8, unsigned),
            // A year has no sign, whatever the flags say.
            T::Year => Kind::Int(2, true),
            T::Float => Kind::Float,
            T::Double => Kind::Double,
            T::Decimal | T::NewDecimal => Kind::Decimal,
            T::Date => Kind::Date,
            T::Timestamp | T::Datetime => Kind::DateTime,
            T::Time => Kind::Time,
            T::Enum | T::Set | T::Json => Kind::Text,
            T::Bit | T::Geometry => Kind::Bytes,
            // The others are strings and blobs, which hold bytes in the
            // binary character set.
            _ if column.is_binary() => Kind::Bytes,
            _ => Kind::Text,
        }
    }
}

/// Whether the values of `column` are text in a character set.
pub(crate) fn is_text(column: &Column) -> bool {
    Kind::of(column) == Kind::Text
}

/// Whether a binary row has the size of a value of `column` before it. Its
/// binary form is then its text form.
pub(crate) fn has_length(column: &Column) -> bool {
    matches!(Kind::of(column), Kind::Decimal | Kind::Text | Kind::Bytes)
}

/// One non-NULL value of `column` from the binary protocol, as JSON.
/// `bytes` is the value as a driver gives it: a string with no length
/// before it, and a date or a time with its length byte.
pub fn to_json(column: &Column, bytes: &[u8]) -> Res<Value> {
    let kind = Kind::of(column);
    let mut r = Reader(bytes);
    let text = match kind {
        Kind::Int(width, unsigned) => int_text(r.take(width.into())?, unsigned),
        Kind::Float => f32::from_le_bytes(r.array()?).to_string(),
        Kind::Double => f64::from_le_bytes(r.array()?).to_string(),
        Kind::Date | Kind::DateTime | Kind::Time => Clock::read(kind, &mut r)?.text(kind),
        _ => return text_to_json(column, bytes),
    };
    r.end()?;
    text_to_json(column, text.as_bytes())
}

/// One non-NULL value of `column` from the text protocol, as JSON.
pub fn text_to_json(column: &Column, bytes: &[u8]) -> Res<Value> {
    let kind = Kind::of(column);
    if kind == Kind::Bytes {
        return Ok(json!(format!("\\x{}", hex::encode(bytes))));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "a text value is not UTF-8".to_owned())?;
    Ok(match kind {
        Kind::Null => return Err("a value of type NULL is not NULL".into()),
        Kind::Int(width, unsigned) => int(text, width, unsigned)?,
        Kind::Float | Kind::Double => json!(float(kind, text)?),
        Kind::Decimal => json!(decimal(text)?),
        Kind::Date | Kind::DateTime | Kind::Time => json!(Clock::parse(kind, text)?.text(kind)),
        Kind::Text | Kind::Bytes => json!(text),
    })
}

/// One recorded value of `column` in the text protocol, in the form that
/// `text_to_json` reads. `None` is NULL.
pub fn to_text(column: &Column, value: &Value) -> Res<Option<Vec<u8>>> {
    if value.is_null() {
        return Ok(None);
    }
    let kind = Kind::of(column);
    let text = || value.as_str().ok_or_else(|| format!("{value} is not text"));
    let text = match kind {
        Kind::Null => return Err(format!("{value} is not NULL, the only value of type NULL")),
        Kind::Int(width, unsigned) => int(&value.to_string(), width, unsigned)?.to_string(),
        Kind::Float | Kind::Double => float(kind, &value.to_string())?.to_string(),
        Kind::Decimal => decimal(text()?)?.to_owned(),
        Kind::Text => text()?.to_owned(),
        Kind::Bytes => {
            let hex_text = text()?.strip_prefix("\\x");
            let hex_text = hex_text.ok_or_else(|| format!("{value} is not \\x hex"))?;
            let bytes = hex::decode(hex_text).map_err(|e| format!("{value}: {e}"))?;
            return Ok(Some(bytes));
        }
        Kind::Date | Kind::DateTime | Kind::Time => Clock::parse(kind, text()?)?.text(kind),
    };
    Ok(Some(text.into_bytes()))
}

/// One recorded value of `column` in the binary protocol, in the form that
/// `to_json` reads. `None` is NULL.
pub fn to_binary(column: &Column, value: &Value) -> Res<Option<Vec<u8>>> {
    let kind = Kind::of(column);
    let Some(text) = to_text(column, value)? else {
        return Ok(None);
    };
    if has_length(column) {
        return Ok(Some(text));
    }
    // `to_text` checked the text of the other kinds, which is ASCII.
    let text = String::from_utf8_lossy(&text);
    let wrong = || format!("{text} is not a value of {kind:?}");
    let mut out = Vec::new();
    match kind {
        Kind::Int(width, _) => {
            let le = text.parse().map(u64::to_le_bytes);
            let le = le.or_else(|_| text.parse().map(i64::to_le_bytes));
            out.extend(&le.map_err(|_| wrong())?[..width.into()]);
        }
        Kind::Float => out.extend(text.parse::<f32>().map_err(|_| wrong())?.to_le_bytes()),
        Kind::Double => out.extend(text.parse::<f64>().map_err(|_| wrong())?.to_le_bytes()),
        _ => Clock::parse(kind, &text)?.write(kind, &mut out)?,
    }
    Ok(Some(out))
}

/// The text of a little-endian integer. A signed one has the sign of its
/// last byte.
fn int_text(bytes: &[u8], unsigned: bool) -> String {
    let mut le = [0; 8];
    le[..bytes.len()].copy_from_slice(bytes);
    if unsigned {
        return u64::from_le_bytes(le).to_string();
    }
    let shift = 64 - 8 * u32::try_from(bytes.len()).unwrap_or(8);
    (i64::from_le_bytes(le) << shift >> shift).to_string()
}

/// An integer that fits in `width` bytes.
fn int(text: &str, width: u8, unsigned: bool) -> Res<Value> {
    let bits = 8 * u32::from(width);
    let number = if unsigned {
        let fits = |n: &u64| n.checked_shr(bits).is_none_or(|high| high == 0);
        text.parse().ok().filter(fits).map(Value::from)
    } else {
        let fits = |n: &i64| matches!(n >> (bits - 1), 0 | -1);
        text.parse().ok().filter(fits).map(Value::from)
    };
    let sign = if unsigned { "an unsigned" } else { "a signed" };
    number.ok_or_else(|| format!("{text} is not {sign} integer of {width} bytes"))
}

/// A finite number. A FLOAT must also be a finite f32: its shortest text
/// gives the same f32 back.
fn float(kind: Kind, text: &str) -> Res<f64> {
    let x = text.parse::<f64>().ok().filter(|x| x.is_finite());
    let narrow = kind == Kind::Float && !text.parse::<f32>().is_ok_and(f32::is_finite);
    x.filter(|_| !narrow)
        .ok_or_else(|| format!("{text} is not a finite value of {kind:?}"))
}

/// DECIMAL text: a sign, digits, and digits after a point.
fn decimal(text: &str) -> Res<&str> {
    let body = text.strip_prefix('-').unwrap_or(text);
    let (int, fraction) = body.split_once('.').unwrap_or((body, "0"));
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if digits(int) && digits(fraction) {
        Ok(text)
    } else {
        Err(format!("{text} is not a decimal number"))
    }
}

/// Text of fields of digits, read from the front.
struct Scan<'a>(&'a str);

impl Scan<'_> {
    /// From `min` to `max` digits, as a number.
    fn digits(&mut self, min: usize, max: usize) -> Option<u64> {
        let digits = self.0.bytes().take(max).take_while(u8::is_ascii_digit);
        let (digits, rest) = self.0.split_at(digits.count());
        self.0 = rest;
        (digits.len() >= min).then(|| digits.parse().ok())?
    }

    /// A mark and two digits.
    fn two(&mut self, mark: char) -> Option<u8> {
        self.0 = self.0.strip_prefix(mark)?;
        u8::try_from(self.digits(2, 2)?).ok()
    }

    /// The microseconds of an optional fraction of 1 to 6 digits.
    fn fraction(&mut self) -> Option<u32> {
        let Some(rest) = self.0.strip_prefix('.') else {
            return Some(0);
        };
        self.0 = rest;
        let digits = self.digits(1, 6)?;
        let scale = 10_u64.pow(u32::try_from(6 - (rest.len() - self.0.len())).ok()?);
        u32::try_from(digits * scale).ok()
    }
}

/// The fields of a DATE, DATETIME, TIMESTAMP, or TIME. MySQL allows the
/// zero date and zero parts, so only the range of each field is checked.
#[derive(Default)]
struct Clock {
    /// A TIME has a sign and can have more than 24 hours.
    negative: bool,
    year: u16,
    month: u8,
    day: u8,
    hours: u64,
    minute: u8,
    second: u8,
    micros: u32,
}

impl Clock {
    /// The binary form: a size, and the fields that it holds. A date has a
    /// size of 0, 4, 7, or 11, and a time a size of 0, 8, or 12, with its
    /// sign and days first. `parse` checks the fields, after `text`.
    fn read(kind: Kind, r: &mut Reader<'_>) -> Res<Clock> {
        let mut at = Clock::default();
        let size = r.u8()?;
        let sizes: &[u8] = match kind {
            Kind::Date => &[0, 4],
            Kind::Time => &[0, 8, 12],
            _ => &[0, 4, 7, 11],
        };
        if !sizes.contains(&size) {
            return Err(format!("a {kind:?} value has the size {size}"));
        }
        if kind == Kind::Time && size > 0 {
            at.negative = match r.u8()? {
                0 => false,
                1 => true,
                sign => return Err(format!("a time has the sign byte {sign}")),
            };
            at.hours = u64::from(r.u32()?) * 24;
        } else if size > 0 {
            (at.year, at.month, at.day) = (u16::from_le_bytes(r.array()?), r.u8()?, r.u8()?);
        }
        if size > 4 {
            at.hours += u64::from(r.u8()?);
            (at.minute, at.second) = (r.u8()?, r.u8()?);
        }
        if size >= 11 {
            at.micros = r.u32()?;
        }
        Ok(at)
    }

    /// The shortest binary form, as a server sends it.
    fn write(&self, kind: Kind, out: &mut Vec<u8>) -> Res<()> {
        let clock = self.hours != 0 || self.minute != 0 || self.second != 0;
        let date = self.year != 0 || self.month != 0 || self.day != 0;
        let size = match kind {
            Kind::Time if self.micros != 0 => 12,
            Kind::Time => 8 * u8::from(clock || self.negative),
            Kind::DateTime if self.micros != 0 => 11,
            Kind::DateTime if clock => 7,
            _ => 4 * u8::from(date),
        };
        out.push(size);
        if kind == Kind::Time && size > 0 {
            let days = u32::try_from(self.hours / 24).map_err(|_| "a time has too many days")?;
            out.push(u8::from(self.negative));
            out.extend(days.to_le_bytes());
        } else if size > 0 {
            out.extend(self.year.to_le_bytes());
            out.extend([self.month, self.day]);
        }
        if size > 4 {
            let hour = u8::try_from(self.hours % 24).map_err(|e| e.to_string())?;
            out.extend([hour, self.minute, self.second]);
        }
        if size >= 11 {
            out.extend(self.micros.to_le_bytes());
        }
        Ok(())
    }

    /// `YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, or `[-]HH:MM:SS` with 2 or more
    /// digits of hours. A time can have a fraction of 1 to 6 digits.
    fn parse(kind: Kind, text: &str) -> Res<Clock> {
        let mut s = Scan(text);
        let mut at = Clock::default();
        let parsed = (|| {
            if kind == Kind::Time {
                if let Some(rest) = s.0.strip_prefix('-') {
                    (at.negative, s.0) = (true, rest);
                }
                at.hours = s.digits(2, 12)?;
            } else {
                at.year = u16::try_from(s.digits(4, 4)?).ok()?;
                (at.month, at.day) = (s.two('-')?, s.two('-')?);
            }
            if kind == Kind::DateTime {
                at.hours = s.two(' ')?.into();
            }
            if kind != Kind::Date {
                (at.minute, at.second) = (s.two(':')?, s.two(':')?);
                at.micros = s.fraction()?;
            }
            s.0.is_empty().then_some(())
        })();
        let days = u32::try_from(at.hours / 24).is_ok();
        let hours = at.hours < 24 || kind == Kind::Time && days;
        let date = at.year <= 9999 && at.month <= 12 && at.day <= 31;
        let clock = at.minute < 60 && at.second < 60 && at.micros < 1_000_000;
        match parsed {
            Some(()) if hours && date && clock => Ok(at),
            _ => Err(format!("{text} is not a valid {kind:?} value")),
        }
    }

    fn text(&self, kind: Kind) -> String {
        let date = format!("{:04}-{:02}-{:02}", self.year, self.month, self.day);
        let (h, m, s) = (self.hours, self.minute, self.second);
        let fraction = match self.micros {
            0 => String::new(),
            micros => format!(".{micros:06}"),
        };
        let clock = format!("{h:02}:{m:02}:{s:02}{fraction}");
        match kind {
            Kind::Date => date,
            Kind::Time if self.negative => format!("-{clock}"),
            Kind::Time => clock,
            _ => format!("{date} {clock}"),
        }
    }
}

#[cfg(test)]
mod tests;
