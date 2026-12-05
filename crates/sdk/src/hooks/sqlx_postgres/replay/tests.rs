use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::Row;

use super::*;
use reproit_wire_postgres::value::{
    BOOL, BPCHAR, FLOAT4, FLOAT8, INT2, INT4, INT8, JSON, JSONB, NUMERIC, TIMESTAMPTZ, UUID,
    VARCHAR,
};

fn field(name: &str, oid: u32) -> Value {
    json!({ "name": name, "dataTypeID": oid })
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct Todo {
    id: i64,
    title: String,
    owner: Option<i32>,
}

#[tokio::test]
async fn recorded_rows_decode_as_tuples_structs_and_by_index_and_name() {
    // The JSON object keeps no column order: `fields` gives it.
    let result = json!({
        "rows": [{"title": "a", "id": 1, "owner": 7}, {"title": "b", "id": 2, "owner": null}],
        "fields": [field("id", INT8), field("title", TEXT), field("owner", INT4)],
    });
    let dir = tempfile::tempdir().unwrap();
    let rows = rows(&result, dir.path()).await.unwrap();
    // The socket is gone when the exchange ends.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let tuples: Vec<(i64, String, Option<i32>)> = rows
        .iter()
        .map(|r| sqlx::FromRow::from_row(r).unwrap())
        .collect();
    assert_eq!(tuples, [(1, "a".into(), Some(7)), (2, "b".into(), None)]);
    let todo: Todo = sqlx::FromRow::from_row(&rows[1]).unwrap();
    let expected = Todo {
        id: 2,
        title: "b".into(),
        owner: None,
    };
    assert_eq!(todo, expected);
    assert_eq!(rows[0].get::<String, _>(1), "a");
    assert_eq!(rows[0].try_get::<Option<i32>, _>("owner").unwrap(), Some(7));
    // As against a live server: the wrong width is a decode error.
    assert!(rows[0].try_get::<i32, _>("id").is_err());
}

#[tokio::test]
async fn every_recorded_type_decodes() {
    let names = ["b", "s", "i", "f", "d", "t", "u", "j", "jb", "v", "c", "n"];
    let oids = [
        BOOL,
        INT2,
        INT4,
        FLOAT4,
        FLOAT8,
        TIMESTAMPTZ,
        UUID,
        JSON,
        JSONB,
    ];
    let oids = oids.into_iter().chain([VARCHAR, BPCHAR, NAME]);
    let fields: Vec<Value> = names.iter().zip(oids).map(|(n, o)| field(n, o)).collect();
    let time = "2026-01-02T03:04:05.123456+00:00";
    let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    let row = json!({"b": true, "s": -3, "i": 70_000, "f": 1.5, "d": 2.25, "t": time,
        "u": uuid, "j": {"a": [1]}, "jb": {"b": 2}, "v": "x", "c": "y  ", "n": "z"});
    let dir = tempfile::tempdir().unwrap();
    let rows = rows(&json!({ "rows": [row], "fields": fields }), dir.path())
        .await
        .unwrap();
    let row = &rows[0];
    assert!(row.get::<bool, _>("b"));
    assert_eq!(row.get::<i16, _>("s"), -3);
    assert_eq!(row.get::<i32, _>("i"), 70_000);
    assert!((row.get::<f32, _>("f") - 1.5).abs() < f32::EPSILON);
    assert!((row.get::<f64, _>("d") - 2.25).abs() < f64::EPSILON);
    let at: DateTime<Utc> = row.get("t");
    assert_eq!(at.to_rfc3339(), time);
    assert_eq!(row.get::<uuid::Uuid, _>("u").to_string(), uuid);
    assert_eq!(row.get::<Value, _>("j"), json!({"a": [1]}));
    assert_eq!(
        row.get::<sqlx::types::Json<Value>, _>("jb").0,
        json!({"b": 2})
    );
    let texts: Vec<String> = ["v", "c", "n"].iter().map(|n| row.get(*n)).collect();
    assert_eq!(texts, ["x", "y  ", "z"]);
}

#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "mood", rename_all = "lowercase")]
enum Mood {
    Happy,
}

#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "posint")]
struct PosInt(i32);

#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "pair")]
struct Pair {
    m: Mood,
    n: PosInt,
}

#[tokio::test]
async fn recorded_types_answer_the_catalog_queries_of_sqlx() {
    let types = json!([
        {"oid": 16_400, "name": "mood", "kind": "enum", "labels": ["happy"]},
        {"oid": 16_401, "name": "mood[]", "kind": "array", "element": 16_400},
        {"oid": 16_402, "name": "pair", "kind": "composite",
            "fields": [["m", 16_400], ["n", 16_403]]},
        {"oid": 16_403, "name": "posint", "kind": "domain", "base": INT4},
    ]);
    let fields = [field("m", 16_400), field("ms", 16_401), field("p", 16_402)];
    let row = json!({"m": "happy", "ms": ["happy", null], "p": {"m": "happy", "n": 2}});
    let result = json!({ "rows": [row], "fields": fields, "types": types });
    let dir = tempfile::tempdir().unwrap();
    let rows = rows(&result, dir.path()).await.unwrap();
    assert_eq!(rows[0].get::<Mood, _>("m"), Mood::Happy);
    let moods: Vec<Option<Mood>> = rows[0].get("ms");
    assert_eq!(moods, [Some(Mood::Happy), None]);
    let pair = Pair {
        m: Mood::Happy,
        n: PosInt(2),
    };
    assert_eq!(rows[0].get::<Pair, _>("p"), pair);
}

#[tokio::test]
async fn rows_that_cannot_replay_fail_with_the_reason() {
    let row = json!({"id": 1});
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let error = |result: Value| async move { rows(&result, path).await.unwrap_err() };
    let no_fields = error(json!({ "rows": [row] })).await;
    assert!(no_fields.contains("no column types"), "{no_fields}");
    let fields = [field("id", INT8), field("id", INT8)];
    let twice = error(json!({ "rows": [row], "fields": fields })).await;
    assert!(twice.contains("two columns are named id"), "{twice}");
    let fields = [field("id", INT2)];
    let wide = error(json!({ "rows": [{"id": 70_000}], "fields": fields })).await;
    assert!(wide.starts_with("column id: "), "{wide}");
    let fields = [field("id", NUMERIC)];
    let numeric = error(json!({ "rows": [{"id": "1.2.3"}], "fields": fields })).await;
    assert!(
        numeric.contains("1.2.3 is not a decimal number"),
        "{numeric}"
    );
    let fields = [field("id", 3_614)]; // tsvector holds text, so it is not hex
    let other = error(json!({ "rows": [row], "fields": fields })).await;
    assert!(other.contains("type OID 3614 is not supported"), "{other}");
    let fields = [field("id", 1_007)];
    let types = [json!({"oid": 1_007, "name": "integer[]", "kind": "array", "element": INT4})];
    let items = json!([{"id": [1, "x"]}]);
    let array = error(json!({ "rows": items, "fields": fields, "types": types })).await;
    assert!(array.contains("\"x\" is not an integer"), "{array}");
    let types = json!([{"oid": 1_007, "kind": "array"}]);
    let broken = error(json!({ "rows": [row], "fields": fields, "types": types })).await;
    assert!(
        broken.starts_with("the recorded column types: "),
        "{broken}"
    );
    // No rows need no fields and no connection.
    assert!(
        rows(&json!({ "rows": [] }), dir.path())
            .await
            .unwrap()
            .is_empty()
    );
}
