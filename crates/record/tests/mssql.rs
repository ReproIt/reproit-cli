//! SQL Server calls, replies, and answers in the record crate.

use reproit_record::{
    Answer, Body, Call, Effect, MssqlCell, MssqlKind, MssqlParam, MssqlType, Protocol, Reply,
};
use serde_json::json;

fn call(kind: MssqlKind, sql: &str) -> Call {
    Call::Mssql { kind, sql: sql.to_owned(), declared: String::new(), params: Vec::new() }
}

fn param(value: Option<&[u8]>) -> MssqlParam {
    MssqlParam {
        name: "@p0".to_owned(),
        type_info: Body::from_bytes(&[0x26, 4]),
        value: value.map(Body::from_bytes),
    }
}

#[test]
fn keys_start_with_mssql_and_ignore_white_space_and_set_prefixes() {
    let a = call(MssqlKind::Executesql, "SET NOCOUNT ON;\n INSERT INTO [T] ([A]) VALUES (@p0);");
    let b = call(MssqlKind::Executesql, "SET NOCOUNT ON; INSERT INTO [T] ([A])  VALUES (@p0);");
    assert!(a.key().as_str().starts_with("mssql:insert:"), "{}", a.key());
    assert_eq!(a.key(), b.key());
    assert_eq!(a.key().protocol(), Protocol::Mssql);
    assert_ne!(
        a.key(),
        call(MssqlKind::Batch, "SET NOCOUNT ON; INSERT INTO [T] ([A]) VALUES (@p0);").key()
    );
    assert!(call(MssqlKind::Login, "").key().as_str().starts_with("mssql:login:"));
    assert!(call(MssqlKind::Transaction, "begin").key().as_str().starts_with("mssql:begin:"));
    assert!(call(MssqlKind::Rpc, "dbo.Proc").key().as_str().starts_with("mssql:exec:"));
}

#[test]
fn params_and_their_types_are_part_of_the_key() {
    let with = |params: Vec<MssqlParam>| Call::Mssql {
        kind: MssqlKind::Executesql,
        sql: "SELECT 1 WHERE @p0 = 1".to_owned(),
        declared: "@p0 int".to_owned(),
        params,
    };
    let one = with(vec![param(Some(&[1, 0, 0, 0]))]);
    assert_ne!(one.key(), with(vec![param(Some(&[2, 0, 0, 0]))]).key());
    assert_ne!(one.key(), with(vec![param(None)]).key());
    let mut wide = param(Some(&[1, 0, 0, 0]));
    wide.type_info = Body::from_bytes(&[0x26, 8]);
    assert_ne!(one.key(), with(vec![wide]).key());
}

#[test]
fn writes_are_found_in_any_statement() {
    let write = |sql| call(MssqlKind::Executesql, sql).is_write();
    assert!(write("SET NOCOUNT ON; UPDATE [T] SET [A] = 1"));
    assert!(write("with x as (select 1) delete from t"));
    assert!(write("MERGE INTO t USING s ON 1=1 WHEN MATCHED THEN DELETE;"));
    assert!(!write("SELECT * FROM t"));
    assert!(!call(MssqlKind::Transaction, "commit").is_write());
    assert!(!call(MssqlKind::Login, "").is_write());
}

#[test]
fn an_effect_validates_and_json_stays_small_and_loads_back() {
    let reply =
        Reply::Mssql { wire: Body::from_bytes(&[0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]) };
    let effect = Effect::new(call(MssqlKind::Batch, "SELECT 1"), reply);
    effect.validate().unwrap();
    let json = serde_json::to_value(&effect).unwrap();
    assert_eq!(json["call"], json!({"mssql": {"kind": "batch", "sql": "SELECT 1"}}));
    assert_eq!(serde_json::from_value::<Effect>(json).unwrap(), effect);
    let mixed =
        Effect::new(call(MssqlKind::Batch, "SELECT 1"), Reply::Mysql { wire: Body::default() });
    assert!(mixed.validate().is_err());
}

#[test]
fn answers_parse_rows_ok_and_errors() {
    let parse = |v| Answer::parse(Protocol::Mssql, &v);
    assert_eq!(
        parse(json!({"columns": ["id", "name", "ok", "n", "big"],
            "rows": [[1, "a", true, 1.5, 5_000_000_000i64], [2, null, false, 2, 1]]}))
        .unwrap(),
        Answer::MssqlRows {
            columns: ["id", "name", "ok", "n", "big"].map(String::from).to_vec(),
            types: vec![
                MssqlType::Int,
                MssqlType::Nvarchar,
                MssqlType::Bit,
                MssqlType::Float,
                MssqlType::Bigint
            ],
            rows: vec![
                vec![
                    MssqlCell::Int(1),
                    MssqlCell::Text("a".into()),
                    MssqlCell::Bool(true),
                    MssqlCell::Float(1.5),
                    MssqlCell::Int(5_000_000_000)
                ],
                vec![
                    MssqlCell::Int(2),
                    MssqlCell::Null,
                    MssqlCell::Bool(false),
                    MssqlCell::Float(2.0),
                    MssqlCell::Int(1)
                ],
            ],
        }
    );
    assert_eq!(parse(json!({"affected_rows": 3})).unwrap(), Answer::MssqlOk { affected_rows: 3 });
    assert_eq!(parse(json!({})).unwrap(), Answer::MssqlOk { affected_rows: 0 });
    let dup = Answer::MssqlError { number: 2627, message: "dup".into() };
    assert_eq!(parse(json!({"error": {"number": 2627, "message": "dup"}})).unwrap(), dup);
    let plain = Answer::MssqlError { number: 50_000, message: "boom".into() };
    assert_eq!(parse(json!({"error": "boom"})).unwrap(), plain);
    let typed = parse(json!({"columns": ["a"], "rows": [[7]], "types": ["bigint"]})).unwrap();
    assert!(matches!(typed, Answer::MssqlRows { types, .. } if types == [MssqlType::Bigint]));
}

#[test]
fn bad_answers_are_refused() {
    for bad in [
        json!({"columns": ["a"], "rows": [[1, 2]]}),
        json!({"columns": ["a"], "rows": [["x"]], "types": ["int"]}),
        json!({"columns": ["a"], "rows": [[300]], "types": ["tinyint"]}),
        json!({"columns": ["a"], "rows": [[1]], "types": ["money"]}),
        json!({"columns": ["a"], "rows": [[1]], "types": []}),
        json!({"error": {"number": -1, "message": "x"}}),
        json!({"error": {"number": 4_000_000_000u64, "message": "x"}}),
        json!({"error": {"number": 1}}),
        json!({"affected_rows": -1}),
        json!({"rows": []}),
        json!([1]),
    ] {
        assert!(Answer::parse(Protocol::Mssql, &bad).is_err(), "{bad}");
    }
}

#[test]
fn guid_decimal_and_datetime2_columns_parse_exactly() {
    let parse = |v| Answer::parse(Protocol::Mssql, &v);
    let answer = parse(json!({
        "columns": ["g", "d", "n", "p", "t"],
        "types": ["uniqueidentifier", "decimal", "NUMERIC", "decimal(18,3)", "datetime2"],
        "rows": [
            ["3F2504E0-4f89-11d3-9A0C-0305e82c3301", "-12.50", 7, 1.5, "2024-05-01T12:34:56.1234567"],
            [null, 0.25, "100", "0", "0001-01-01 00:00:00"],
        ],
    }))
    .unwrap();
    let Answer::MssqlRows { types, rows, .. } = answer else { panic!() };
    assert_eq!(
        types,
        [
            MssqlType::Uniqueidentifier,
            MssqlType::Decimal { precision: 38, scale: 2 },
            MssqlType::Decimal { precision: 38, scale: 0 },
            MssqlType::Decimal { precision: 18, scale: 3 },
            MssqlType::Datetime2
        ]
    );
    let guid = [
        0x3f, 0x25, 0x04, 0xe0, 0x4f, 0x89, 0x11, 0xd3, 0x9a, 0x0c, 0x03, 0x05, 0xe8, 0x2c, 0x33,
        0x01,
    ];
    let dec = |negative, magnitude| MssqlCell::Decimal { negative, magnitude };
    assert_eq!(
        rows[0],
        [
            MssqlCell::Guid(guid),
            dec(true, 1250),
            dec(false, 7),
            dec(false, 1500),
            MssqlCell::Datetime2 { days: 739_006, ticks: 452_961_234_567 },
        ]
    );
    assert_eq!(
        rows[1],
        [
            MssqlCell::Null,
            dec(false, 25),
            dec(false, 100),
            dec(false, 0),
            MssqlCell::Datetime2 { days: 0, ticks: 0 }
        ]
    );
    // Digits past 15 stay exact in a string and a 38 digit value fits.
    let wide = "-12345678901234567890123456789012345.678";
    let answer = parse(json!({"columns": ["d"], "types": ["decimal"], "rows": [[wide]]}));
    let Answer::MssqlRows { rows, .. } = answer.unwrap() else { panic!() };
    assert_eq!(rows[0][0], dec(true, 12_345_678_901_234_567_890_123_456_789_012_345_678));
}

/// `SqlClient` reads a `DateOnly` column only from a `date` column.
#[test]
fn date_columns_parse_to_days_and_bad_dates_are_refused() {
    let one = |value: serde_json::Value| {
        Answer::parse(
            Protocol::Mssql,
            &json!({"columns": ["a"], "rows": [[value]], "types": ["date"]}),
        )
    };
    let Answer::MssqlRows { types, rows, .. } = one(json!("2024-05-01")).unwrap() else { panic!() };
    assert_eq!(types, [MssqlType::Date]);
    assert_eq!(rows[0][0], MssqlCell::Date { days: 739_006 });
    let Answer::MssqlRows { rows, .. } = one(json!("0001-01-01")).unwrap() else { panic!() };
    assert_eq!(rows[0][0], MssqlCell::Date { days: 0 });
    let Answer::MssqlRows { rows, .. } = one(json!(null)).unwrap() else { panic!() };
    assert_eq!(rows[0][0], MssqlCell::Null);
    for bad in [
        json!("2024-02-30"),
        json!("2024-05-01T00:00:00"),
        json!("2024-5-1"),
        json!("0000-01-01"),
        json!("2024-05-01-01"),
        json!(20_240_501),
    ] {
        assert!(one(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn bad_guid_decimal_and_datetime2_values_are_refused() {
    let one = |kind: &str, value: serde_json::Value| json!({"columns": ["a"], "rows": [[value]], "types": [kind]});
    for bad in [
        one("uniqueidentifier", json!("3f2504e0-4f89-11d3-9a0c-0305e82c330")),
        one("uniqueidentifier", json!("{3f2504e0-4f89-11d3-9a0c-0305e82c3301}")),
        one("uniqueidentifier", json!("zf2504e0-4f89-11d3-9a0c-0305e82c3301")),
        one("uniqueidentifier", json!(5)),
        one("decimal", json!("1e3")),
        one("decimal", json!("1.")),
        one("decimal", json!("abc")),
        one("decimal", json!(true)),
        one("decimal(5,2)", json!("1.234")),
        one("decimal(5,2)", json!("1234.5")),
        one("decimal(0,0)", json!(1)),
        one("decimal(39,0)", json!(1)),
        one("decimal(5,6)", json!(1)),
        one("decimal(5,2,1)", json!(1)),
        one("decimal(x)", json!(1)),
        one("decimal", json!("123456789012345678901234567890123456789")),
        one("datetime2", json!("2024-02-30T00:00:00")),
        one("datetime2", json!("2024-05-01")),
        one("datetime2", json!("2024-05-01T24:00:00")),
        one("datetime2", json!("2024-05-01T12:34:56.12345678")),
        one("datetime2", json!("2024-05-01T12:34:56.")),
        one("datetime2", json!("2024-05-01T12:34:56Z")),
        one("datetime2", json!("0000-01-01T00:00:00")),
        one("datetime2", json!(20_240_501)),
    ] {
        let err = Answer::parse(Protocol::Mssql, &bad);
        assert!(err.is_err(), "{bad}");
    }
    // The error for an unknown type lists the type names that an answer can use.
    let err = Answer::parse(Protocol::Mssql, &one("money", json!(1))).unwrap_err().to_string();
    assert!(err.contains("uniqueidentifier") && err.contains("datetime2"), "{err}");
    // Inference does not turn a string into a GUID, decimal, or date type.
    let text = json!({"columns": ["a"], "rows": [["3f2504e0-4f89-11d3-9a0c-0305e82c3301"]]});
    let Answer::MssqlRows { types, .. } = Answer::parse(Protocol::Mssql, &text).unwrap() else {
        panic!()
    };
    assert_eq!(types, [MssqlType::Nvarchar]);
}
