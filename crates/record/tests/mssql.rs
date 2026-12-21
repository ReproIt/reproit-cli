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
