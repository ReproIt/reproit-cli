//! The timezone of the capture host. Drivers such as Node `pg` write a `Date` in the timezone of
//! the process, so a replay in another timezone sends other bytes for the same instant.

use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const MAX_TIMEZONE_BYTES: usize = 128;

/// An IANA name (`America/Los_Angeles`) or a POSIX rule (`PST8PDT,M3.2.0,M11.1.0`, `<+03>-3`)
/// that `TZ` may hold. A path is refused, because replay sets this value on the app.
#[must_use]
pub fn is_timezone(value: &str) -> bool {
    let known = |b: u8| b.is_ascii_alphanumeric() || b"+-_/,.:<>".contains(&b);
    !value.is_empty()
        && value.len() <= MAX_TIMEZONE_BYTES
        && !value.starts_with(['/', ':'])
        && value.bytes().all(known)
}

/// The recorded UTC offset when `actual` equals `expected` except for timestamps that name the
/// same instant with another offset. `None` for any other difference.
#[must_use]
pub fn offset_only_change(expected: &Value, actual: &Value) -> Option<time::UtcOffset> {
    let mut offset = None;
    same_but_offset(expected, actual, &mut offset).then_some(offset)?
}

fn same_but_offset(want: &Value, got: &Value, offset: &mut Option<time::UtcOffset>) -> bool {
    match (want, got) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_but_offset(a, b, offset))
        }
        (Value::Object(a), Value::Object(b)) => {
            let same = |(k, a)| b.get(k).is_some_and(|b| same_but_offset(a, b, offset));
            a.len() == b.len() && a.iter().all(same)
        }
        (Value::String(a), Value::String(b)) if a != b => {
            let parse = |text: &str| OffsetDateTime::parse(text, &Rfc3339).ok();
            let (Some(a), Some(b)) = (parse(a), parse(b)) else { return false };
            offset.get_or_insert(a.offset());
            a == b && a.offset() != b.offset()
        }
        _ => want == got,
    }
}
