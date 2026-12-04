use serde_json::{Value, json};

use super::*;

const INT4_ARRAY: u32 = 1_007;
const TEXT_ARRAY: u32 = 1_009;
const INT4RANGE: u32 = 3_904;
const PAIR: u32 = 16_400;
const PAIR_ARRAY: u32 = 16_401;
const STORE: u32 = 16_402;
const LTREE: u32 = 16_403;

/// The types of a test database: a composite `pair (label text, n int4)`,
/// its array, `hstore`, and `ltree`.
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
        (INT4RANGE, json!("\\x0201")),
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
    let two_dimensions = [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 23];
    assert!(error(INT4_ARRAY, &two_dimensions).contains("more than one dimension"));
    assert!(error(PAIR, &[0, 0, 0, 3]).contains("other fields"));
    let null_key = [0, 0, 0, 1, 255, 255, 255, 255, 255, 255, 255, 255];
    assert!(error(STORE, &null_key).contains("key is NULL"));
    let wrong = |oid: u32, value: Value| to_binary(oid, &types(), &value).unwrap_err();
    assert!(wrong(INT2, json!(70_000)).contains("out of range"));
    assert!(wrong(DATE, json!("2026-13-01")).contains("2026-13-01"));
    assert!(wrong(UUID, json!("x")).contains("\"x\""));
    assert!(wrong(INT4RANGE, json!("0201")).contains("hex"));
    assert!(wrong(PAIR, json!({"label": "x"})).contains("field n is missing"));
    assert!(wrong(PAIR, json!([1])).contains("not an object"));
    assert!(wrong(INT4_ARRAY, json!([1, "x"])).contains("\"x\" is not an integer"));
}
