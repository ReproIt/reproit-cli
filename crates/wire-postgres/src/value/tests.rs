use serde_json::{Value, json};

use super::*;

const INT4_ARRAY: u32 = 1_007;
const TEXT_ARRAY: u32 = 1_009;
const INT4RANGE: u32 = 3_904;
const PAIR: u32 = 16_400;
const PAIR_ARRAY: u32 = 16_401;
const STORE: u32 = 16_402;
const LTREE: u32 = 16_403;
const TEXTRANGE: u32 = 16_404;
const INT4MULTIRANGE: u32 = 4_451;

/// The types of a test database: a composite `pair (label text, n int4)`,
/// its array, `hstore`, `ltree`, and a range of text.
struct Described(Vec<(String, u32)>);

impl Types for Described {
    fn codec(&self, oid: u32) -> Result<Codec<'_>, String> {
        Ok(match oid {
            INT4_ARRAY => Codec::Array(INT4),
            TEXT_ARRAY => Codec::Array(TEXT),
            PAIR => Codec::Composite(&self.0),
            PAIR_ARRAY => Codec::Array(PAIR),
            STORE => Codec::Store,
            LTREE => Codec::Versioned,
            INT4RANGE => Codec::Range(INT4),
            TEXTRANGE => Codec::Range(TEXT),
            INT4MULTIRANGE => Codec::Multirange(INT4RANGE),
            oid => Codec::Builtin(oid),
        })
    }
}

fn types() -> Described {
    Described(vec![("label".into(), TEXT), ("n".into(), INT4)])
}

fn round_trip(oid: u32, value: &Value) -> Value {
    let bytes = to_binary(oid, &types(), value).unwrap().unwrap();
    to_json(oid, &types(), &bytes).unwrap()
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
        assert_eq!(round_trip(NUMERIC, &json!(text)), json!(text));
    }
    // As Postgres sends them: digits in base 10000, the weight, the sign,
    // and the scale.
    let bytes = |text: &str| to_binary(NUMERIC, &types(), &json!(text)).unwrap().unwrap();
    let expected = [0, 2, 0, 0, 0, 0, 0, 4, 0x04, 0xD2, 0x16, 0x2E];
    assert_eq!(bytes("1234.5678"), expected);
    assert_eq!(bytes("-0.0001"), [0, 1, 0xFF, 0xFF, 0x40, 0, 0, 4, 0, 1]);
    for wrong in [json!("1e5"), json!("1.2.3"), json!("-"), json!(1.5)] {
        assert!(to_binary(NUMERIC, &types(), &wrong).is_err(), "{wrong}");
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
        (INT4_ARRAY, json!([1, null, 3])),
        (INT4_ARRAY, json!([])),
        (TEXT_ARRAY, json!(["a@b.test", null])),
    ];
    for (oid, value) in values {
        assert_eq!(round_trip(oid, &value), value, "{oid}");
    }
}

#[test]
fn composites_stores_and_versioned_text_keep_their_form() {
    let pairs = json!([{"label": "a@b.test", "n": 1}, null, {"label": null, "n": null}]);
    let values = [
        (PAIR, json!({"label": "x", "n": 7})),
        (PAIR_ARRAY, pairs),
        (STORE, json!({"a": "1", "b": null})),
        (STORE, json!({})),
        (LTREE, json!("top.science")),
    ];
    for (oid, value) in values {
        assert_eq!(round_trip(oid, &value), value, "{oid}");
    }
    // As Postgres sends a composite: the field count, then the type OID,
    // the size, and the bytes of each field.
    let bytes = to_binary(PAIR, &types(), &json!({"label": "x", "n": null}));
    let label = [0, 0, 0, 25, 0, 0, 0, 1, b'x'];
    let n = [0, 0, 0, 23, 255, 255, 255, 255];
    assert_eq!(
        bytes.unwrap().unwrap(),
        [&[0, 0, 0, 2][..], &label, &n].concat()
    );
    let ltree = to_binary(LTREE, &types(), &json!("a.b")).unwrap().unwrap();
    assert_eq!(ltree, b"\x01a.b");
}

#[test]
fn values_that_do_not_fit_their_type_fail_with_the_reason() {
    let error = |oid: u32, bytes: &[u8]| to_json(oid, &types(), bytes).unwrap_err();
    assert!(error(INT4, &[0, 0, 1]).contains("too short"));
    assert!(error(INT4, &[0; 5]).contains("too long"));
    assert!(error(3_614, &[0; 4]).contains("OID 3614 is not supported"));
    let seven_dimensions = [0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 23];
    assert!(error(INT4_ARRAY, &seven_dimensions).contains("more than six dimensions"));
    assert!(error(INT4RANGE, &[0x20]).contains("unknown flags 0x20"));
    assert!(error(PAIR, &[0, 0, 0, 3]).contains("other fields"));
    let null_key = [0, 0, 0, 1, 255, 255, 255, 255, 255, 255, 255, 255];
    assert!(error(STORE, &null_key).contains("key is NULL"));
    let wrong = |oid: u32, value: Value| to_binary(oid, &types(), &value).unwrap_err();
    assert!(wrong(INT2, json!(70_000)).contains("out of range"));
    assert!(wrong(DATE, json!("2026-13-01")).contains("2026-13-01"));
    assert!(wrong(UUID, json!("x")).contains("\"x\""));
    assert!(wrong(BYTEA, json!("0201")).contains("hex"));
    let range = json!({"lower": 1, "upper": null, "lower_inc": "yes", "upper_inc": false});
    assert!(wrong(INT4RANGE, range).contains("lower_inc of"));
    let ragged = json!({"lower_bounds": [1, 1], "items": [[1, 2], [3]]});
    assert!(wrong(INT4_ARRAY, ragged).contains("is not an array of 2 items"));
    let deep = json!({"lower_bounds": [1, 1, 1, 1, 1, 1, 1], "items": []});
    assert!(wrong(INT4_ARRAY, deep).contains("more than six dimensions"));
    assert!(wrong(RECORD, json!([[23]])).contains("not a record"));
    assert!(wrong(PAIR, json!({"label": "x"})).contains("field n is missing"));
    assert!(wrong(PAIR, json!([1])).contains("not an object"));
    assert!(wrong(INT4_ARRAY, json!([1, "x"])).contains("\"x\" is not an integer"));
}

#[test]
fn ranges_keep_their_bounds_as_values_and_their_exact_bytes() {
    let values = [
        (
            INT4RANGE,
            json!({"lower": 1, "upper": 5, "lower_inc": true, "upper_inc": false}),
        ),
        (
            INT4RANGE,
            json!({"lower": null, "upper": 3, "lower_inc": false, "upper_inc": false}),
        ),
        (INT4RANGE, json!({"empty": true})),
        (
            TEXTRANGE,
            json!({"lower": "a@b.test", "upper": null, "lower_inc": true, "upper_inc": false}),
        ),
        (
            INT4MULTIRANGE,
            json!([{"lower": 1, "upper": 2, "lower_inc": true, "upper_inc": false}]),
        ),
        (INT4MULTIRANGE, json!([])),
    ];
    for (oid, value) in values {
        assert_eq!(round_trip(oid, &value), value, "{value}");
    }
    // As Postgres sends `[1,5)`: the flags, then the size and the bytes of
    // each bound. An infinite bound has no bytes.
    let bytes = |oid: u32, value: Value| to_binary(oid, &types(), &value).unwrap().unwrap();
    let closed = json!({"lower": 1, "upper": 5, "lower_inc": true, "upper_inc": false});
    let expected = [0x02, 0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0, 5];
    assert_eq!(bytes(INT4RANGE, closed.clone()), expected);
    let open = json!({"lower": null, "upper": 3, "lower_inc": false, "upper_inc": true});
    assert_eq!(bytes(INT4RANGE, open), [0x0C, 0, 0, 0, 4, 0, 0, 0, 3]);
    assert_eq!(bytes(INT4RANGE, json!({"empty": true})), [0x01]);
    let multirange = bytes(INT4MULTIRANGE, json!([closed]));
    assert_eq!(
        multirange,
        [&[0, 0, 0, 1, 0, 0, 0, 17][..], &expected].concat()
    );
}

#[test]
fn arrays_keep_their_dimensions_and_lower_bounds() {
    let values = [
        json!({"lower_bounds": [1, 1], "items": [[1, null], [3, 4]]}),
        json!({"lower_bounds": [0], "items": [1, 2]}),
        json!({"lower_bounds": [0, 1], "items": [[1, 2], [3, 4]]}),
        json!([1, null]),
        json!([]),
    ];
    for value in values {
        assert_eq!(round_trip(INT4_ARRAY, &value), value, "{value}");
    }
    // Two dimensions of length 2 and 1, from 0 and 1, with a NULL: the
    // header, then the cells with the last dimension varying fastest.
    let value = json!({"lower_bounds": [0, 1], "items": [[7], [null]]});
    let bytes = to_binary(INT4_ARRAY, &types(), &value).unwrap().unwrap();
    let header = [2, 1, 23, 2, 0, 1, 1].map(i32::to_be_bytes).concat();
    let cells = [&[0, 0, 0, 4, 0, 0, 0, 7][..], &[255; 4]].concat();
    assert_eq!(bytes, [header, cells].concat());
    let record = json!([[23, 1], [25, "a@b.test"], [23, null]]);
    assert_eq!(round_trip(RECORD, &record), record);
}
