//! The one codec between the binary format of a Postgres value and the JSON
//! of a capture. Record reads each cell as raw bytes and makes JSON that
//! redaction can read: text as strings, numbers as numbers, NUMERIC as an
//! exact decimal string, dates and timestamps as ISO strings. Other types
//! that hold no text (`HEX`) keep their exact bytes as `\x` hex. Replay
//! makes the same bytes again, so `sqlx` decodes the same values.
//!
//! Only types that `sqlx` knows without the catalog are recorded: a type of
//! one database (an enum, a composite, `citext`) has an OID that `sqlx`
//! looks up with a query, which the replay server does not answer.

use std::fmt::Write as _;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta};
use serde_json::{Value, json};
use sqlx::TypeInfo;
use sqlx::postgres::{PgTypeInfo, PgTypeKind};

pub(super) const BOOL: u32 = 16;
pub(super) const NAME: u32 = 19;
pub(super) const INT8: u32 = 20;
pub(super) const INT2: u32 = 21;
pub(super) const INT4: u32 = 23;
pub(super) const TEXT: u32 = 25;
pub(super) const JSON: u32 = 114;
pub(super) const FLOAT4: u32 = 700;
pub(super) const FLOAT8: u32 = 701;
const UNKNOWN: u32 = 705;
const MONEY: u32 = 790;
pub(super) const BPCHAR: u32 = 1042;
pub(super) const VARCHAR: u32 = 1043;
const DATE: u32 = 1082;
const TIMESTAMP: u32 = 1114;
pub(super) const TIMESTAMPTZ: u32 = 1184;
pub(super) const NUMERIC: u32 = 1700;
const VOID: u32 = 2278;
pub(super) const UUID: u32 = 2950;
pub(super) const JSONB: u32 = 3802;
/// BYTEA, "CHAR", OID, TIME, TIMETZ, INTERVAL, and the geometric, network, bit,
/// and range types.
const HEX: [u32; 25] = [
    17, 18, 26, 1083, 600, 601, 602, 603, 604, 628, 650, 718, 774, 829, 869, 1186, 1266, 1560,
    1562, 3904, 3906, 3908, 3910, 3912, 3926,
];

const NUMERIC_NEGATIVE: u16 = 0x4000;
const NUMERIC_SPECIAL: [(u16, &str); 3] =
    [(0xC000, "NaN"), (0xD000, "Infinity"), (0xF000, "-Infinity")];
const DAY_MICROS: i64 = 86_400_000_000;

type Res<T> = Result<T, String>;

/// A column type: its OID, and for an array the OID of its elements.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Ty {
    pub(super) oid: u32,
    pub(super) element: Option<u32>,
}

impl Ty {
    /// `sqlx` names its own types in capitals, and a type that it looked up
    /// in the catalog by its lower case `regtype` name, which replay lacks.
    pub(super) fn of(info: &PgTypeInfo) -> Res<Ty> {
        if info.name().bytes().any(|b| b.is_ascii_lowercase()) {
            return Err(format!("type {} is not supported", info.name()));
        }
        let oid = |info: &PgTypeInfo| info.oid().map_or(0, |oid| oid.0);
        let element = match info.kind() {
            PgTypeKind::Array(element) => Some(oid(element)),
            _ => None,
        };
        let oid = oid(info);
        Ok(Ty { oid, element })
    }
}

const fn scalar(oid: u32) -> Ty {
    Ty { oid, element: None }
}

struct Reader<'a>(&'a [u8]);

/// One big-endian number of type `$t`.
macro_rules! read {
    ($r:expr, $t:ty) => {
        <$t>::from_be_bytes($r.bytes()?)
    };
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Res<&'a [u8]> {
        let split = self.0.split_at_checked(length);
        let (head, rest) = split.ok_or("a value is too short")?;
        self.0 = rest;
        Ok(head)
    }

    fn bytes<const N: usize>(&mut self) -> Res<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap_or([0; N]))
    }

    fn text(&mut self) -> Res<&'a str> {
        std::str::from_utf8(std::mem::take(&mut self.0)).map_err(|e| e.to_string())
    }
}

/// One non-NULL cell as JSON.
pub(super) fn to_json(ty: Ty, bytes: &[u8]) -> Res<Value> {
    let mut r = Reader(bytes);
    let value = match ty.element {
        Some(element) => array_json(element, &mut r)?,
        None => scalar_json(ty.oid, &mut r)?,
    };
    match r.0 {
        [] => Ok(value),
        _ => Err("a value is too long".into()),
    }
}

fn array_json(element: u32, r: &mut Reader<'_>) -> Res<Value> {
    let dimensions = read!(r, i32);
    r.take(8)?; // the NULL flag and the element OID
    match dimensions {
        0 => return Ok(json!([])),
        1 => {}
        _ => return Err("an array of more than one dimension is not supported".into()),
    }
    let length = read!(r, i32);
    r.take(4)?; // the lower bound
    let ty = scalar(element);
    let cell = |r: &mut Reader<'_>| match usize::try_from(read!(r, i32)) {
        Err(_) => Ok(Value::Null),
        Ok(size) => to_json(ty, r.take(size)?),
    };
    let cells = (0..length).map(|_| cell(r));
    cells.collect::<Res<_>>().map(Value::Array)
}

fn scalar_json(oid: u32, r: &mut Reader<'_>) -> Res<Value> {
    let parsed = |text: &str| serde_json::from_str(text).map_err(|e| e.to_string());
    // NaN and the infinities have no JSON number.
    let float = |x: f64| json!(x).as_f64().map_or(json!(x.to_string()), Value::from);
    Ok(match oid {
        BOOL => json!(read!(r, u8) != 0),
        INT2 => json!(read!(r, i16)),
        INT4 => json!(read!(r, i32)),
        INT8 | MONEY => json!(read!(r, i64)),
        FLOAT4 => float(f64::from(read!(r, f32))),
        FLOAT8 => float(read!(r, f64)),
        NUMERIC => json!(numeric_text(r)?),
        TEXT | VARCHAR | BPCHAR | NAME | UNKNOWN | VOID => json!(r.text()?),
        UUID => json!(uuid::Uuid::from_bytes(r.bytes()?).to_string()),
        JSON => parsed(r.text()?)?,
        JSONB if read!(r, u8) == 1 => parsed(r.text()?)?,
        DATE => match read!(r, i32) {
            i32::MAX => json!("infinity"),
            i32::MIN => json!("-infinity"),
            days => json!(time_text(DATE, i64::from(days).saturating_mul(DAY_MICROS))?),
        },
        TIMESTAMP | TIMESTAMPTZ => match read!(r, i64) {
            i64::MAX => json!("infinity"),
            i64::MIN => json!("-infinity"),
            micros => json!(time_text(oid, micros)?),
        },
        _ if HEX.contains(&oid) => json!(format!("\\x{}", hex::encode(std::mem::take(&mut r.0)))),
        _ => return Err(format!("type OID {oid} is not supported")),
    })
}

/// Microseconds from 2000-01-01, the Postgres epoch, as ISO text.
fn time_text(oid: u32, micros: i64) -> Res<String> {
    let at = epoch().checked_add_signed(TimeDelta::microseconds(micros));
    let at = at.ok_or("a time is out of range")?;
    Ok(match oid {
        DATE => at.date().to_string(),
        TIMESTAMP => format!("{at:?}"),
        _ => at.and_utc().to_rfc3339(),
    })
}

fn epoch() -> NaiveDateTime {
    let day = NaiveDate::from_ymd_opt(2000, 1, 1);
    day.unwrap_or_default().into()
}

/// NUMERIC as decimal text, never through f64: the base-10000 digits, the
/// weight of the first digit, the sign, and the scale.
fn numeric_text(r: &mut Reader<'_>) -> Res<String> {
    let count = usize::try_from(read!(r, i16)).map_err(|e| e.to_string())?;
    let (weight, sign, scale) = (i32::from(read!(r, i16)), read!(r, u16), read!(r, u16));
    let digits: Vec<u16> = (0..count).map(|_| Ok(read!(r, u16))).collect::<Res<_>>()?;
    if let Some((_, text)) = NUMERIC_SPECIAL.iter().find(|(s, _)| *s == sign) {
        return Ok((*text).to_owned());
    }
    if sign & !NUMERIC_NEGATIVE != 0 || digits.iter().any(|d| *d >= 10_000) {
        return Err("a numeric value is not valid".into());
    }
    let digit = |i: i32| {
        digits
            .get(usize::try_from(i).unwrap_or(usize::MAX))
            .map_or(0, |d| *d)
    };
    let mut text = String::from(if sign == NUMERIC_NEGATIVE { "-" } else { "" });
    let first = if weight < 0 { 0 } else { digit(0) };
    let _ = write!(text, "{first}");
    for i in 1..=weight {
        let _ = write!(text, "{:04}", digit(i));
    }
    let mut fraction = String::new();
    for i in (weight + 1..).take(usize::from(scale).div_ceil(4)) {
        let _ = write!(fraction, "{:04}", digit(i));
    }
    fraction.truncate(scale.into());
    let point = if scale > 0 { "." } else { "" };
    Ok(format!("{text}{point}{fraction}"))
}

/// One recorded value in the binary format of its type. `None` is NULL.
pub(super) fn to_binary(ty: Ty, value: &Value) -> Res<Option<Vec<u8>>> {
    if value.is_null() {
        return Ok(None);
    }
    let mut out = Vec::new();
    let Some(element) = ty.element else {
        scalar_binary(ty.oid, value, &mut out)?;
        return Ok(Some(out));
    };
    let Some(items) = value.as_array() else {
        return Err(format!("{value} is not an array"));
    };
    let length = i32::try_from(items.len()).map_err(|e| e.to_string())?;
    let nulls = i32::from(items.iter().any(Value::is_null));
    // One dimension, or none when empty, and its length and lower bound.
    let (dimensions, oid) = (i32::from(length > 0), element.cast_signed());
    let header = [dimensions, nulls, oid, length, 1];
    let header = &header[..if length > 0 { 5 } else { 3 }];
    out.extend(header.iter().flat_map(|n| n.to_be_bytes()));
    for item in items {
        let bytes = to_binary(scalar(element), item)?;
        let size = bytes.as_ref().map_or(Ok(-1), |b| i32::try_from(b.len()));
        out.extend(size.map_err(|e| e.to_string())?.to_be_bytes());
        out.extend(bytes.unwrap_or_default());
    }
    Ok(Some(out))
}

fn number<T: TryFrom<i64>>(value: &Value) -> Res<T> {
    let Some(number) = value.as_i64() else {
        return Err(format!("{value} is not an integer"));
    };
    T::try_from(number).map_err(|_| format!("{value} is out of range"))
}

fn scalar_binary(oid: u32, value: &Value, out: &mut Vec<u8>) -> Res<()> {
    let wrong = |e: &dyn std::fmt::Display| format!("{value}: {e}");
    let text = || value.as_str().ok_or_else(|| wrong(&"not text"));
    let named = value.as_str().and_then(|text| text.parse().ok());
    let float = || value.as_f64().or(named).ok_or_else(|| wrong(&"float"));
    let truth = value.as_bool().ok_or_else(|| wrong(&"not a bool"));
    let uuid = |text| uuid::Uuid::parse_str(text).map_err(|e| wrong(&e));
    match oid {
        BOOL => out.push(u8::from(truth?)),
        INT2 => out.extend(number::<i16>(value)?.to_be_bytes()),
        INT4 => out.extend(number::<i32>(value)?.to_be_bytes()),
        INT8 | MONEY => out.extend(number::<i64>(value)?.to_be_bytes()),
        #[expect(clippy::cast_possible_truncation, reason = "it came from an f32")]
        FLOAT4 => out.extend((float()? as f32).to_be_bytes()),
        FLOAT8 => out.extend(float()?.to_be_bytes()),
        NUMERIC => numeric_binary(text()?, out)?,
        TEXT | VARCHAR | BPCHAR | NAME | UNKNOWN | VOID => out.extend(text()?.as_bytes()),
        UUID => out.extend(uuid(text()?)?.into_bytes()),
        JSON => out.extend(value.to_string().as_bytes()),
        // The binary jsonb format is a version byte, 1, and the text.
        JSONB => out.extend([&[1][..], value.to_string().as_bytes()].concat()),
        DATE | TIMESTAMP | TIMESTAMPTZ => out.extend(time_binary(oid, text()?)?),
        _ if HEX.contains(&oid) => {
            let hex_text = text()?.strip_prefix("\\x").ok_or_else(|| wrong(&"hex"))?;
            out.extend(hex::decode(hex_text).map_err(|e| wrong(&e))?);
        }
        _ => return Err(format!("type OID {oid} is not supported")),
    }
    Ok(())
}

/// ISO text as microseconds from the Postgres epoch, or days for a `DATE`.
/// The infinities are the largest and smallest values.
fn time_binary(oid: u32, text: &str) -> Res<Vec<u8>> {
    let at = match text {
        "infinity" if oid == DATE => return Ok(i32::MAX.to_be_bytes().to_vec()),
        "-infinity" if oid == DATE => return Ok(i32::MIN.to_be_bytes().to_vec()),
        "infinity" => return Ok(i64::MAX.to_be_bytes().to_vec()),
        "-infinity" => return Ok(i64::MIN.to_be_bytes().to_vec()),
        _ if oid == DATE => text.parse::<NaiveDate>().map(NaiveDateTime::from),
        _ if oid == TIMESTAMP => text.parse(),
        _ => DateTime::parse_from_rfc3339(text).map(|at| at.naive_utc()),
    };
    let micros = (at.map_err(|e| format!("{text}: {e}"))? - epoch()).num_microseconds();
    let micros = micros.ok_or_else(|| format!("{text} is out of range"))?;
    Ok(match i32::try_from(micros / DAY_MICROS) {
        Ok(days) if oid == DATE => days.to_be_bytes().to_vec(),
        _ => micros.to_be_bytes().to_vec(),
    })
}

/// Decimal text as NUMERIC: the digits in groups of four from the point.
fn numeric_binary(text: &str, out: &mut Vec<u8>) -> Res<()> {
    let special = NUMERIC_SPECIAL.iter().find(|(_, t)| *t == text);
    let (negative, body) = text.strip_prefix('-').map_or((false, text), |b| (true, b));
    let (int, fraction) = body.split_once('.').unwrap_or((body, ""));
    let digits_only = int
        .bytes()
        .chain(fraction.bytes())
        .all(|b| b.is_ascii_digit());
    if special.is_none() && (int.is_empty() || !digits_only) {
        return Err(format!("{text} is not a decimal number"));
    }
    let (int_width, fraction_width) = (int.len().div_ceil(4) * 4, fraction.len().div_ceil(4) * 4);
    let all = match special {
        Some(_) => String::new(),
        None => format!("{int:0>int_width$}{fraction:0<fraction_width$}"),
    };
    let group = |c: &[u8]| c.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0'));
    let mut groups: Vec<u16> = all.as_bytes().chunks(4).map(group).collect();
    let zeros = groups.iter().take_while(|g| **g == 0).count();
    groups.drain(..zeros);
    while groups.last() == Some(&0) {
        groups.pop();
    }
    let weight = i64::try_from(int_width / 4).unwrap_or(i64::MAX) - 1;
    let weight = if groups.is_empty() {
        0
    } else {
        weight - i64::try_from(zeros).unwrap_or(0)
    };
    let sign = match special {
        Some((sign, _)) => *sign,
        None if negative && !groups.is_empty() => NUMERIC_NEGATIVE,
        None => 0,
    };
    let too_large = |_| format!("{text} is too large for NUMERIC");
    out.extend(
        i16::try_from(groups.len())
            .map_err(too_large)?
            .to_be_bytes(),
    );
    out.extend(i16::try_from(weight).map_err(too_large)?.to_be_bytes());
    out.extend(sign.to_be_bytes());
    out.extend(
        u16::try_from(fraction.len())
            .map_err(too_large)?
            .to_be_bytes(),
    );
    out.extend(groups.iter().flat_map(|g| g.to_be_bytes()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use sqlx::postgres::types::{Oid, PgInterval, PgMoney, PgRange, PgTimeTz};
    use sqlx::types::BigDecimal;
    use sqlx::types::ipnetwork::IpNetwork;
    use sqlx::{Column, Row};

    use super::*;

    const INT4_ARRAY: u32 = 1_007;
    const INT4RANGE: u32 = 3_904;

    fn round_trip(ty: Ty, value: &Value) -> Value {
        let bytes = to_binary(ty, value).unwrap().unwrap();
        to_json(ty, &bytes).unwrap()
    }

    #[test]
    fn numeric_text_is_exact_both_ways() {
        let texts = [
            "0",
            "1",
            "-1",
            "10000",
            "0.0001",
            "-0.000120",
            "1.50",
            "100.000",
            "9999.9999",
            "0.00",
            "NaN",
            "Infinity",
            "-Infinity",
            "12345678901234567890123456789012345678901234567890.123456789",
        ];
        for text in texts {
            assert_eq!(round_trip(scalar(NUMERIC), &json!(text)), json!(text));
        }
        // As Postgres sends them: digits in base 10000, the weight, the sign,
        // and the scale.
        let bytes = |text: &str| to_binary(scalar(NUMERIC), &json!(text)).unwrap().unwrap();
        let expected = [0, 2, 0, 0, 0, 0, 0, 4, 0x04, 0xD2, 0x16, 0x2E];
        assert_eq!(bytes("1234.5678"), expected);
        assert_eq!(bytes("-0.0001"), [0, 1, 0xFF, 0xFF, 0x40, 0, 0, 4, 0, 1]);
        for wrong in [json!("1e5"), json!("1.2.3"), json!("-"), json!(1.5)] {
            assert!(to_binary(scalar(NUMERIC), &wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn times_floats_arrays_and_hex_keep_their_form() {
        let values = [
            (DATE, json!("2026-01-02")),
            (DATE, json!("1999-12-31")),
            (DATE, json!("-infinity")),
            (TIMESTAMP, json!("2026-01-02T03:04:05.123456")),
            (TIMESTAMP, json!("infinity")),
            (TIMESTAMPTZ, json!("2026-01-02T03:04:05.123456+00:00")),
            (FLOAT8, json!("NaN")),
            (FLOAT8, json!("-inf")),
            (FLOAT4, json!(1.5)),
            (MONEY, json!(-1234)),
            (INT4RANGE, json!("\\x0201")),
        ];
        for (oid, value) in values {
            assert_eq!(round_trip(scalar(oid), &value), value, "{oid}");
        }
        let int4s = Ty {
            oid: INT4_ARRAY,
            element: Some(INT4),
        };
        for value in [json!([1, null, 3]), json!([])] {
            assert_eq!(round_trip(int4s, &value), value);
        }
        let texts = Ty {
            oid: 1_009,
            element: Some(TEXT),
        };
        assert_eq!(
            round_trip(texts, &json!(["a@b.test", null])),
            json!(["a@b.test", null])
        );
    }

    #[test]
    fn values_that_do_not_fit_their_type_fail_with_the_reason() {
        let error = |ty: Ty, bytes: &[u8]| to_json(ty, bytes).unwrap_err();
        assert!(error(scalar(INT4), &[0, 0, 1]).contains("too short"));
        assert!(error(scalar(INT4), &[0; 5]).contains("too long"));
        assert!(error(scalar(3_614), &[0; 4]).contains("OID 3614 is not supported"));
        let two_dimensions = [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 23];
        let array = Ty {
            oid: INT4_ARRAY,
            element: Some(INT4),
        };
        assert!(error(array, &two_dimensions).contains("more than one dimension"));
        let wrong = |oid: u32, value: Value| to_binary(scalar(oid), &value).unwrap_err();
        assert!(wrong(INT2, json!(70_000)).contains("out of range"));
        assert!(wrong(DATE, json!("2026-13-01")).contains("2026-13-01"));
        assert!(wrong(UUID, json!("x")).contains("\"x\""));
        assert!(wrong(INT4RANGE, json!("0201")).contains("hex"));
    }

    /// A Postgres container that is removed when the test ends.
    struct Postgres(String);

    impl Postgres {
        fn start() -> Option<Postgres> {
            let docker = || Command::new("docker");
            let mut info = docker();
            info.arg("info").stdout(Stdio::null()).stderr(Stdio::null());
            if !info.status().is_ok_and(|status| status.success()) {
                return None;
            }
            let output = docker()
                .args(["run", "--rm", "-d", "-e", "POSTGRES_USER=reproit"])
                .args([
                    "-e",
                    "POSTGRES_HOST_AUTH_METHOD=trust",
                    "-p",
                    "127.0.0.1::5432",
                ])
                .arg("postgres:17-alpine")
                .output()
                .unwrap();
            assert!(output.status.success(), "docker run: {output:?}");
            let postgres = Postgres(String::from_utf8(output.stdout).unwrap().trim().to_owned());
            let deadline = Instant::now() + Duration::from_secs(60);
            let ready = [
                "exec",
                &postgres.0,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "reproit",
            ];
            while !docker()
                .args(ready)
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
            {
                assert!(Instant::now() < deadline, "Postgres did not start");
                std::thread::sleep(Duration::from_millis(200));
            }
            Some(postgres)
        }

        fn url(&self) -> String {
            let output = Command::new("docker")
                .args(["port", &self.0, "5432/tcp"])
                .output();
            let text = String::from_utf8(output.unwrap().stdout).unwrap();
            let port = text
                .lines()
                .next()
                .unwrap()
                .rsplit(':')
                .next()
                .unwrap()
                .to_owned();
            format!("postgres://reproit@127.0.0.1:{port}/reproit")
        }
    }

    impl Drop for Postgres {
        fn drop(&mut self) {
            let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
        }
    }

    const TYPES_SQL: &str = "SELECT true AS b, 3::int2 AS s, 70000 AS i, 9000000000 AS l, \
        1.5::float4 AS f4, '-Infinity'::float8 AS f8, \
        '12345678901234567890.123456789'::numeric AS n, '-0.000120'::numeric AS n2, \
        '12.34'::money AS m, 12345::oid AS o, 'q'::\"char\" AS ch, 'a@b.test'::text AS t, \
        'x'::varchar AS v, 'ab'::char(4) AS c, '\\x00ff'::bytea AS by, \
        'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid AS u, '{\"a\": [1]}'::json AS j, \
        '{\"b\": 2}'::jsonb AS jb, '2026-01-02'::date AS d, '03:04:05.123456'::time AS tm, \
        '03:04:05+02'::timetz AS tz, '2026-01-02 03:04:05.123456'::timestamp AS ts, \
        '2026-01-02 03:04:05.123456Z'::timestamptz AS tstz, \
        '1 mon 2 days 03:04:05'::interval AS iv, '192.168.0.1/24'::inet AS ip, \
        ARRAY[1, NULL, 3] AS ia, ARRAY['x', NULL] AS ta, '[1,5)'::int4range AS r";

    /// Asserts that each column decodes to the same value from both rows.
    macro_rules! same {
        ($live:expr, $replayed:expr, $($name:literal: $t:ty),* $(,)?) => {$(
            let live = $live.try_get::<Option<$t>, _>($name).unwrap();
            assert_eq!(live, $replayed.try_get::<Option<$t>, _>($name).unwrap(), $name);
        )*};
    }

    #[tokio::test]
    async fn live_rows_and_replayed_rows_decode_the_same() {
        let Some(postgres) = Postgres::start() else {
            eprintln!("SKIPPED live_rows_and_replayed_rows_decode_the_same: no Docker");
            return;
        };
        let pool = sqlx::PgPool::connect(&postgres.url()).await.unwrap();
        let nulls = vec!["NULL"; 28].join(", ");
        let sql = format!("{TYPES_SQL} UNION ALL SELECT {nulls}");
        let live = sqlx::query(&sql).fetch_all(&pool).await.unwrap();
        let columns = live[0].columns();
        let fields: Vec<Value> = columns.iter().map(super::super::field_json).collect();
        let result = json!({ "rows": super::super::rows_json(&live), "fields": fields });
        let row = &result["rows"][0];
        assert_eq!(row["n"], json!("12345678901234567890.123456789"));
        assert_eq!(row["n2"], json!("-0.000120"));
        assert_eq!(
            (&row["t"], &row["m"], &row["f8"]),
            (&json!("a@b.test"), &json!(1234), &json!("-inf"))
        );
        assert_eq!(
            (&row["d"], &row["ia"]),
            (&json!("2026-01-02"), &json!([1, null, 3]))
        );
        assert_eq!(result["rows"][1]["ia"], Value::Null);
        let dir = tempfile::tempdir().unwrap();
        let replayed = super::super::wire::rows(&result, dir.path()).await.unwrap();
        for (live, replayed) in live.iter().zip(&replayed) {
            same!(live, replayed, "b": bool, "s": i16, "i": i32, "l": i64, "f4": f32,
                "f8": f64, "n": BigDecimal, "n2": BigDecimal, "m": PgMoney, "o": Oid, "ch": i8,
                "t": String, "v": String, "c": String, "by": Vec<u8>, "u": uuid::Uuid,
                "j": Value, "jb": Value, "d": chrono::NaiveDate, "tm": chrono::NaiveTime,
                "tz": PgTimeTz, "ts": chrono::NaiveDateTime,
                "tstz": chrono::DateTime<chrono::Utc>, "iv": PgInterval, "ip": IpNetwork,
                "ia": Vec<Option<i32>>, "ta": Vec<Option<String>>, "r": PgRange<i32>);
        }
        assert_eq!(replayed.len(), 2);
    }

    #[tokio::test]
    async fn a_type_of_one_database_gives_the_live_rows_and_a_null() {
        let Some(postgres) = Postgres::start() else {
            eprintln!("SKIPPED a_type_of_one_database_gives_the_live_rows_and_a_null: no Docker");
            return;
        };
        let pool = super::super::PgPool::connect(&postgres.url())
            .await
            .unwrap();
        super::super::raw_sql("CREATE TYPE mood AS ENUM ('happy')")
            .execute(&pool)
            .await
            .unwrap();
        // The app gets its live rows, as before the SDK.
        let sql = "SELECT 'happy'::mood AS m, ARRAY['happy'::mood] AS ms, 1 AS k";
        let rows = super::super::query(sql).fetch_all(&pool).await.unwrap();
        let raw = rows[0].try_get_raw("m").unwrap();
        assert_eq!(raw.as_bytes().unwrap(), b"happy");
        let recorded = super::super::rows_json(&rows);
        assert_eq!(recorded, [json!({ "m": null, "ms": null, "k": 1 })]);
        let reason = Ty::of(rows[0].columns()[0].type_info()).unwrap_err();
        assert_eq!(reason, "type mood is not supported");
    }
}
