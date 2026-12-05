use serde_json::json;

use super::*;
use crate::column::{BINARY_CHARSET, BINARY_FLAG};

fn column(column_type: ColumnType, flags: u16, charset: Option<u16>) -> Column {
    Column {
        name: "c".into(),
        column_type,
        flags,
        charset,
        decimals: 0,
        max_length: 0,
    }
}

fn plain(column_type: ColumnType) -> Column {
    column(column_type, 0, None)
}

fn unsigned(column_type: ColumnType) -> Column {
    column(column_type, UNSIGNED_FLAG, None)
}

fn bytes(column_type: ColumnType) -> Column {
    column(column_type, BINARY_FLAG, Some(BINARY_CHARSET))
}

/// The value replays in both protocols and reads back as the same JSON.
fn round_trip(column: &Column, value: &Value) {
    let binary = to_binary(column, value).unwrap().unwrap();
    let read = to_json(column, &binary);
    assert_eq!(read.as_ref(), Ok(value), "{column:?} binary {binary:?}");
    let text = to_text(column, value).unwrap().unwrap();
    let read = text_to_json(column, &text);
    assert_eq!(read.as_ref(), Ok(value), "{column:?} text {text:?}");
}

fn error(column: &Column, value: &Value) -> String {
    to_binary(column, value).unwrap_err()
}

#[test]
fn integers_round_trip_at_the_edges_of_each_width() {
    use ColumnType::{Int24, Long, LongLong, Short, Tiny, Year};
    let signed = [
        (Tiny, json!(-128)),
        (Tiny, json!(127)),
        (Short, json!(-32_768)),
        (Int24, json!(-8_388_608)),
        (Long, json!(i32::MIN)),
        (LongLong, json!(i64::MIN)),
        (LongLong, json!(i64::MAX)),
        (Long, json!(0)),
    ];
    for (ty, value) in signed {
        round_trip(&plain(ty), &value);
    }
    let no_sign = [
        (Tiny, json!(255)),
        (Short, json!(65_535)),
        (Long, json!(u32::MAX)),
        (LongLong, json!(u64::MAX)),
        (Year, json!(2024)),
        (Year, json!(0)),
    ];
    for (ty, value) in no_sign {
        round_trip(&unsigned(ty), &value);
    }
    // A year has no sign even with no flag.
    round_trip(&plain(Year), &json!(2155));
}

#[test]
fn integers_have_the_bytes_of_a_live_server() {
    let binary = |c: &Column, v: Value| to_binary(c, &v).unwrap().unwrap();
    assert_eq!(binary(&plain(ColumnType::Tiny), json!(-1)), [0xff]);
    assert_eq!(
        binary(&plain(ColumnType::Int24), json!(-2)),
        [0xfe, 0xff, 0xff, 0xff]
    );
    let max = binary(&unsigned(ColumnType::LongLong), json!(u64::MAX));
    assert_eq!(max, [0xff; 8]);
    assert_eq!(binary(&plain(ColumnType::Year), json!(2024)), [0xe8, 0x07]);
    let read = to_json(&unsigned(ColumnType::LongLong), &[0xff; 8]);
    assert_eq!(read, Ok(json!(u64::MAX)));
    assert_eq!(
        to_json(&plain(ColumnType::Short), &[0x00, 0x80]),
        Ok(json!(-32_768))
    );
}

#[test]
fn floats_round_trip_with_their_shortest_text() {
    for value in [json!(1.5), json!(0.1), json!(-3.402_823_5e38), json!(1e-45)] {
        round_trip(&plain(ColumnType::Float), &value);
    }
    for value in [json!(2.25), json!(-1e300), json!(5e-324), json!(0.1)] {
        round_trip(&plain(ColumnType::Double), &value);
    }
    // FLOAT 0.1 is the f32 nearest to 0.1, recorded as 0.1, not as its
    // f64 digits.
    let float = to_json(&plain(ColumnType::Float), &0.1_f32.to_le_bytes());
    assert_eq!(float, Ok(json!(0.1)));
    let text = text_to_json(&plain(ColumnType::Float), b"3.5");
    assert_eq!(text, Ok(json!(3.5)));
}

#[test]
fn decimals_stay_exact_text() {
    let decimal = plain(ColumnType::NewDecimal);
    for text in ["-12.3400", "0", "123456789012345678901234567890.000000001"] {
        round_trip(&decimal, &json!(text));
    }
    round_trip(&plain(ColumnType::Decimal), &json!("1.5"));
    let binary = to_binary(&decimal, &json!("-1.50")).unwrap().unwrap();
    assert_eq!(binary, b"-1.50");
}

#[test]
fn text_types_are_strings_and_bytes_are_hex() {
    use ColumnType::{
        Bit, Blob, Enum, Geometry, Json, LongBlob, Set, String, TinyBlob, VarChar, VarString,
    };
    for ty in [
        VarChar, VarString, String, Blob, TinyBlob, LongBlob, Enum, Set, Json,
    ] {
        for text in ["héllo", "", "{\"a\":1}"] {
            round_trip(&column(ty, 0, Some(255)), &json!(text));
        }
    }
    for ty in [VarString, String, Blob] {
        round_trip(&bytes(ty), &json!("\\x00ff10"));
        round_trip(&bytes(ty), &json!("\\x"));
    }
    round_trip(&plain(Bit), &json!("\\x05"));
    round_trip(&plain(Geometry), &json!("\\x00000000010100"));
    // With no character set, the BINARY flag tells bytes from text. With
    // one, a `_bin` collation of text is still text.
    round_trip(&column(Blob, BINARY_FLAG, None), &json!("\\xff"));
    round_trip(&column(Blob, BINARY_FLAG, Some(255)), &json!("text"));
    // JSON is the text that the server sent, not parsed.
    let read = to_json(&column(Json, BINARY_FLAG, Some(63)), b"{\"a\": [1]}");
    assert_eq!(read, Ok(json!("{\"a\": [1]}")));
    let binary = to_json(&bytes(Blob), &[0, 1, 0xab]);
    assert_eq!(binary, Ok(json!("\\x0001ab")));
}

#[test]
fn dates_and_times_round_trip_with_zero_parts_and_microseconds() {
    use ColumnType::{Date, Datetime, Time, Timestamp};
    for text in ["2024-02-29", "0000-00-00", "2024-00-00", "9999-12-31"] {
        round_trip(&plain(Date), &json!(text));
    }
    let moments = [
        "2024-01-02 03:04:05",
        "2024-01-02 00:00:00",
        "2024-01-02 00:00:00.000001",
        "2024-01-02 03:04:05.999999",
        "0000-00-00 00:00:00",
        "9999-12-31 23:59:59.500000",
    ];
    for text in moments {
        round_trip(&plain(Datetime), &json!(text));
        round_trip(&plain(Timestamp), &json!(text));
    }
    let times = [
        "00:00:00",
        "-00:00:00",
        "12:34:56",
        "-25:00:00",
        "-838:59:59",
        "-838:59:59.000001",
        "100:00:00.500000",
        "00:00:00.000001",
    ];
    for text in times {
        round_trip(&plain(Time), &json!(text));
    }
}

#[test]
fn dates_and_times_have_the_shortest_bytes_of_a_live_server() {
    use ColumnType::{Date, Datetime, Time};
    let binary = |ty, text: &str| to_binary(&plain(ty), &json!(text)).unwrap().unwrap();
    assert_eq!(binary(Date, "2024-01-02"), [4, 0xe8, 0x07, 1, 2]);
    assert_eq!(binary(Date, "0000-00-00"), [0]);
    assert_eq!(binary(Datetime, "0000-00-00 00:00:00"), [0]);
    assert_eq!(
        binary(Datetime, "2024-01-02 00:00:00"),
        [4, 0xe8, 0x07, 1, 2]
    );
    let seconds = [7, 0xe8, 0x07, 1, 2, 3, 4, 5];
    assert_eq!(binary(Datetime, "2024-01-02 03:04:05"), seconds);
    let micros = [11, 0xe8, 0x07, 1, 2, 3, 4, 5, 6, 0, 0, 0];
    assert_eq!(binary(Datetime, "2024-01-02 03:04:05.000006"), micros);
    assert_eq!(binary(Time, "00:00:00"), [0]);
    assert_eq!(binary(Time, "-00:00:00"), [8, 1, 0, 0, 0, 0, 0, 0, 0]);
    let days = [12, 1, 1, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0];
    assert_eq!(binary(Time, "-25:02:03.000004"), days);
    // A driver gives a date with its size byte, as the row holds it.
    let read = to_json(&plain(Datetime), &micros);
    assert_eq!(read, Ok(json!("2024-01-02 03:04:05.000006")));
}

#[test]
fn text_dates_and_times_read_as_the_same_json_as_binary_ones() {
    use ColumnType::{Datetime, Time, Year};
    let text = |ty, bytes: &[u8]| text_to_json(&plain(ty), bytes).unwrap();
    let datetime = text(Datetime, b"2024-01-02 03:04:05.123");
    assert_eq!(datetime, json!("2024-01-02 03:04:05.123000"));
    assert_eq!(text(Time, b"-838:59:59.000000"), json!("-838:59:59"));
    assert_eq!(text(Year, b"0000"), json!(0));
}

#[test]
fn null_is_none_in_both_protocols() {
    for ty in [
        ColumnType::Long,
        ColumnType::VarChar,
        ColumnType::Date,
        ColumnType::Null,
    ] {
        assert_eq!(to_binary(&plain(ty), &Value::Null), Ok(None));
        assert_eq!(to_text(&plain(ty), &Value::Null), Ok(None));
    }
    let null = plain(ColumnType::Null);
    assert!(error(&null, &json!(1)).contains("the only value of type NULL"));
    assert!(text_to_json(&null, b"1").is_err());
}

#[test]
fn values_that_do_not_fit_their_column_fail_with_the_reason() {
    use ColumnType::{Blob, Date, Datetime, Double, Float, NewDecimal, Time, Tiny, VarChar};
    let cases = [
        (
            plain(Tiny),
            json!(128),
            "128 is not a signed integer of 1 bytes",
        ),
        (
            unsigned(Tiny),
            json!(-1),
            "-1 is not an unsigned integer of 1 bytes",
        ),
        (plain(Tiny), json!("5"), "\"5\" is not a signed integer"),
        (plain(Tiny), json!(1.5), "1.5 is not a signed integer"),
        (plain(Float), json!(1e39), "is not a finite value of Float"),
        (plain(Double), json!("x"), "is not a finite value of Double"),
        (
            plain(NewDecimal),
            json!("1.2.3"),
            "1.2.3 is not a decimal number",
        ),
        (
            plain(NewDecimal),
            json!("-.5"),
            "-.5 is not a decimal number",
        ),
        (plain(NewDecimal), json!(1.5), "1.5 is not text"),
        (plain(VarChar), json!(5), "5 is not text"),
        (bytes(Blob), json!("00ff"), "is not \\x hex"),
        (bytes(Blob), json!("\\xzz"), "Invalid character"),
        (
            plain(Date),
            json!("2024-13-01"),
            "2024-13-01 is not a valid Date",
        ),
        (plain(Date), json!("2024-1-01"), "is not a valid Date"),
        (
            plain(Date),
            json!("2024-01-02 00:00:00"),
            "is not a valid Date",
        ),
        (
            plain(Datetime),
            json!("2024-01-02 24:00:00"),
            "is not a valid DateTime",
        ),
        (
            plain(Datetime),
            json!("2024-01-02 03:04:05.1234567"),
            "is not a valid",
        ),
        (plain(Time), json!("00:60:00"), "is not a valid Time"),
        (plain(Time), json!("1:00:00"), "is not a valid Time"),
        (plain(Time), json!("--1:00:00"), "is not a valid Time"),
        (
            plain(Time),
            json!("999999999999:00:00"),
            "is not a valid Time",
        ),
    ];
    for (column, value, reason) in cases {
        let error = error(&column, &value);
        assert!(error.contains(reason), "{value}: {error}");
    }
}

#[test]
fn bytes_from_a_server_that_do_not_fit_their_column_fail() {
    use ColumnType::{Date, Datetime, Long, Time, Tiny, VarChar};
    let cases: [(Column, &[u8], &str); 7] = [
        (plain(Tiny), &[1, 2], "a value is too long"),
        (plain(Long), &[1, 2], "a value is too short"),
        (
            plain(Date),
            &[7, 0xe8, 7, 1, 2, 3, 4, 5],
            "a Date value has the size 7",
        ),
        (
            plain(Time),
            &[5, 0, 0, 0, 0, 0],
            "a Time value has the size 5",
        ),
        (plain(Time), &[8, 2, 0, 0, 0, 0, 0, 0, 0], "the sign byte 2"),
        (
            plain(Datetime),
            &[7, 0xe8, 7, 1, 2, 24, 0, 0],
            "is not a valid DateTime",
        ),
        (plain(VarChar), &[0xff], "not UTF-8"),
    ];
    for (column, bytes, reason) in cases {
        let error = to_json(&column, bytes).unwrap_err();
        assert!(error.contains(reason), "{bytes:?}: {error}");
    }
}
