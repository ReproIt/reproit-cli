//! Parsers for the SQL Server answer cells that need more than a JSON number or string: GUIDs,
//! exact decimals, `date`, and `datetime2` values. Each one fails closed on a value it cannot hold.

use time::{Date, Month};

/// The most digits of a `decimal`, which SQL Server fixes at 38.
pub(crate) const MAX_PRECISION: u8 = 38;
const TICKS_PER_SECOND: u64 = 10_000_000;
const FRACTION_DIGITS: usize = 7;

/// A GUID in text order. `8-4-4-4-12` hex digits, either case, no braces.
pub(crate) fn parse_guid(text: &str) -> Option<[u8; 16]> {
    let groups: Vec<&str> = text.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    if groups.len() != 5 || groups.iter().zip(lens).any(|(g, n)| g.len() != n) {
        return None;
    }
    let hex: String = groups.concat();
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Splits `-12.50` into its sign, integer digits, and fraction digits. No exponent, no `+`.
fn split_decimal(text: &str) -> Option<(bool, &str, &str)> {
    let (negative, rest) = text.strip_prefix('-').map_or((false, text), |r| (true, r));
    let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let well_formed = !int.is_empty() && digits(int) && digits(frac);
    let dotted_empty = rest.contains('.') && frac.is_empty();
    (well_formed && !dotted_empty).then_some((negative, int, frac))
}

/// The number of fraction digits that `text` writes, or `None` when it is not a decimal.
pub(crate) fn decimal_scale(text: &str) -> Option<usize> {
    split_decimal(text).map(|(_, _, frac)| frac.len())
}

/// The sign and the digits of `text` as an integer with `scale` fraction digits. `None` when
/// `text` has more fraction digits than `scale` (no rounding) or more than `precision` digits.
pub(crate) fn parse_decimal(text: &str, precision: u8, scale: u8) -> Option<(bool, u128)> {
    let (negative, int, frac) = split_decimal(text)?;
    if frac.len() > usize::from(scale) {
        return None;
    }
    let int = int.trim_start_matches('0');
    if int.len() + usize::from(scale) > usize::from(precision) {
        return None;
    }
    let padding = "0".repeat(usize::from(scale) - frac.len());
    // The leading 0 keeps an all-zero value from being an empty string.
    let magnitude: u128 = format!("0{int}{frac}{padding}").parse().ok()?;
    Some((negative && magnitude != 0, magnitude))
}

/// An ISO-8601 date and time without a zone, `2024-05-01T12:34:56.1234567`. The fraction has up
/// to 7 digits. Returns the days since 0001-01-01 and the 100 ns ticks since midnight.
pub(crate) fn parse_datetime2(text: &str) -> Option<(u32, u64)> {
    let (date, time) = text.split_once(['T', ' '])?;
    let days = parse_date(date)?;
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut clock = clock.split(':');
    let hours = number(clock.next()?, 2)?;
    let minutes = number(clock.next()?, 2)?;
    let secs = number(clock.next()?, 2)?;
    let fraction_ok = fraction.len() <= FRACTION_DIGITS
        && fraction.bytes().all(|b| b.is_ascii_digit())
        && (fraction.is_empty() != time.contains('.'));
    if clock.next().is_some() || hours > 23 || minutes > 59 || secs > 59 || !fraction_ok {
        return None;
    }
    let ticks: u64 = format!("{fraction:0<7}").parse().ok()?;
    let seconds = u64::from(hours * 3600 + minutes * 60 + secs);
    Some((days, seconds * TICKS_PER_SECOND + ticks))
}

/// An ISO-8601 date, `2024-05-01`, as the days since 0001-01-01.
pub(crate) fn parse_date(text: &str) -> Option<u32> {
    let mut parts = text.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    if parts.next().is_some() || year == 0 {
        return None;
    }
    let month = Month::try_from(u8::try_from(month).ok()?).ok()?;
    let date = Date::from_calendar_date(i32::try_from(year).ok()?, month, u8::try_from(day).ok()?);
    let days = date.ok()?.to_julian_day()
        - Date::from_calendar_date(1, Month::January, 1).ok()?.to_julian_day();
    u32::try_from(days).ok()
}

/// `text` as a number when it is exactly `width` ASCII digits.
fn number(text: &str, width: usize) -> Option<u32> {
    (text.len() == width && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}
