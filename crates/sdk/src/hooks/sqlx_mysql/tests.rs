//! Record and replay through the real `sqlx` MySQL client. The row server of
//! `reproit_wire_mysql` stands in for a live server in record mode, so each
//! column type goes from `sqlx` to the capture JSON, through a capture write
//! and read, and back to `sqlx`.

use std::str::FromStr;

use reproit_wire_mysql::{ColumnType, Endpoint, Listener, Reply, serve};
use serde_json::{Value, json};
use sqlx::mysql::types::{MySqlTime, MySqlTimeSign};
use sqlx::types::chrono::{NaiveDate, NaiveDateTime};
use sqlx::types::{BigDecimal, Json};
use sqlx::{ConnectOptions, Connection};

use super::*;
use crate::mode::HookError;

const UNSIGNED: u16 = 32;
const BINARY: u16 = 128;
const BLOB: u16 = 16;
const ENUM: u16 = 256;
const SET: u16 = 2048;
const ZEROFILL: u16 = 64;
const NOT_NULL: u16 = 1;
const PRIMARY_KEY: u16 = 2;

fn column(name: &str, column_type: ColumnType, flags: u16) -> Column {
    Column {
        name: name.into(),
        column_type,
        flags,
        charset: None,
        decimals: 0,
        max_length: 0,
    }
}

/// A column of each type, a row of values in the form of the codec, and a
/// row of NULLs.
fn every_type() -> (Vec<Column>, Vec<Vec<Value>>) {
    use ColumnType as T;
    let mut flag = column("flag", T::Tiny, 0);
    flag.max_length = 1;
    let recorded = [
        (column("id", T::LongLong, NOT_NULL | PRIMARY_KEY), json!(7)),
        (column("tiny", T::Tiny, 0), json!(-128)),
        (column("small", T::Short, 0), json!(-32_768)),
        (column("medium", T::Int24, 0), json!(-8_388_608)),
        (column("int", T::Long, 0), json!(i32::MIN)),
        (column("big", T::LongLong, 0), json!(i64::MIN)),
        (column("utiny", T::Tiny, UNSIGNED), json!(255)),
        (column("uint", T::Long, UNSIGNED), json!(u32::MAX)),
        (column("ubig", T::LongLong, UNSIGNED), json!(u64::MAX)),
        (flag, json!(1)),
        (column("float", T::Float, 0), json!(1.5)),
        (column("double", T::Double, 0), json!(-2.25)),
        (column("decimal", T::NewDecimal, 0), json!("-12.3400")),
        (column("varchar", T::VarString, 0), json!("héllo")),
        (column("char", T::String, 0), json!("ab")),
        (column("text", T::Blob, BLOB), json!("long text")),
        (column("enum", T::String, ENUM), json!("b")),
        (column("set", T::String, SET), json!("a,b")),
        (
            column("json", T::Json, BINARY | BLOB),
            json!("{\"a\": [1]}"),
        ),
        (column("varbinary", T::VarString, BINARY), json!("\\x00ff")),
        (column("blob", T::Blob, BINARY | BLOB), json!("\\xdeadbeef")),
        (column("bit", T::Bit, UNSIGNED), json!("\\x0105")),
        (column("date", T::Date, BINARY), json!("2024-02-29")),
        (
            column("datetime", T::Datetime, BINARY),
            json!("2024-01-02 03:04:05.000006"),
        ),
        (
            column("timestamp", T::Timestamp, BINARY),
            json!("2024-01-02 03:04:05"),
        ),
        (column("time", T::Time, BINARY), json!("-838:59:58.000001")),
        (column("year", T::Year, UNSIGNED | ZEROFILL), json!(2024)),
        (column("nothing", T::Null, BINARY), Value::Null),
    ];
    let (columns, values): (Vec<_>, Vec<_>) = recorded.into_iter().unzip();
    let nulls = vec![Value::Null; columns.len()];
    (columns, vec![values, nulls])
}

/// The rows that `sqlx` reads from a server that answers with `reply`.
async fn fetched(reply: &Reply) -> Vec<MySqlRow> {
    let dir = tempfile::tempdir().unwrap();
    let (listener, endpoint) = Listener::bind(dir.path()).unwrap();
    let options = match &endpoint {
        Endpoint::Unix(path) => sqlx::mysql::MySqlConnectOptions::new().socket(path),
        Endpoint::Tcp(port) => sqlx::mysql::MySqlConnectOptions::new().port(*port),
    };
    let client = async {
        let mut connection = options.username("app").connect().await.unwrap();
        let rows = sqlx::query("SELECT * FROM t").fetch_all(&mut connection);
        let rows = rows.await.unwrap();
        connection.close().await.unwrap();
        rows
    };
    let (served, rows) = tokio::join!(serve(listener, reply), client);
    served.unwrap();
    rows
}

/// The capture JSON after a write and a read, as the CLI reads it.
fn written_and_read(result: &Value) -> Value {
    serde_json::from_str(&serde_json::to_string(result).unwrap()).unwrap()
}

fn as_objects(columns: &[Column], rows: &[Vec<Value>]) -> Vec<Value> {
    let object = |row: &Vec<Value>| -> Value {
        let names = columns.iter().map(|c| c.name.clone());
        Value::Object(names.zip(row.iter().cloned()).collect())
    };
    rows.iter().map(object).collect()
}

#[tokio::test]
async fn every_type_records_and_replays_as_the_same_rows() {
    let (columns, values) = every_type();
    let live = fetched(&Reply::rows(&columns, &values).unwrap()).await;
    let done = MySqlQueryResult {
        rows_affected: 2,
        last_insert_id: 0,
    };
    let result = result_json(&live, done);
    assert_eq!(result["rows"], json!(as_objects(&columns, &values)));
    assert_eq!(result["fields"], json!(columns));
    assert_eq!(
        (
            result["rows_affected"].as_u64(),
            result["last_insert_id"].as_u64()
        ),
        (Some(2), Some(0))
    );
    let dir = tempfile::tempdir().unwrap();
    let replayed = replay::rows(&written_and_read(&result), dir.path())
        .await
        .unwrap();
    // The socket is gone when the exchange ends.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(result_json(&replayed, done), result);
    let row = &replayed[0];
    assert!(row.get::<bool, _>("flag"));
    assert_eq!(row.get::<u64, _>("ubig"), u64::MAX);
    let decimal = BigDecimal::from_str("-12.3400").unwrap();
    assert_eq!(row.get::<BigDecimal, _>("decimal"), decimal);
    assert_eq!(row.get::<Json<Value>, _>("json").0, json!({"a": [1]}));
    assert_eq!(row.get::<Vec<u8>, _>("blob"), [0xde, 0xad, 0xbe, 0xef]);
    let at = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap();
    let at = at.and_hms_micro_opt(3, 4, 5, 6).unwrap();
    assert_eq!(row.get::<NaiveDateTime, _>("datetime"), at);
    let time: MySqlTime = row.get("time");
    assert_eq!(time.sign(), MySqlTimeSign::Negative);
    assert_eq!(replayed[1].get::<Option<String>, _>("varchar"), None);
    // As against a live server: the wrong sign is a decode error.
    assert!(row.try_get::<i64, _>("ubig").is_err());
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct Todo {
    id: i64,
    title: String,
    owner: Option<u32>,
}

#[tokio::test]
async fn replayed_rows_decode_as_tuples_structs_and_by_index() {
    let result = json!({
        "rows": [{"title": "a", "id": 1, "owner": 7}, {"id": 2, "title": "b", "owner": null}],
        "fields": [column("id", ColumnType::LongLong, 0), column("title", ColumnType::VarString, 0),
            column("owner", ColumnType::Long, UNSIGNED)],
    });
    let dir = tempfile::tempdir().unwrap();
    let rows = replay::rows(&result, dir.path()).await.unwrap();
    let tuples: Vec<(i64, String, Option<u32>)> = rows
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
}

/// `serde_json` reads many doubles one unit in the last place off unless
/// `float_roundtrip` is on. This one is `17 / 70`, a plain price ratio.
#[tokio::test]
async fn a_double_keeps_its_value_through_a_capture_write_and_read() {
    let double = 17.0_f64 / 70.0;
    let columns = [column("ratio", ColumnType::Double, 0)];
    let live = fetched(&Reply::rows(&columns, &[vec![json!(double)]]).unwrap()).await;
    let result = result_json(&live, MySqlQueryResult::default());
    let dir = tempfile::tempdir().unwrap();
    let replayed = replay::rows(&written_and_read(&result), dir.path()).await;
    assert_eq!(
        replayed.unwrap()[0].get::<f64, _>("ratio").to_bits(),
        double.to_bits()
    );
}

#[tokio::test]
async fn two_columns_of_one_name_or_no_fields_fail_replay_with_the_reason() {
    let id = column("id", ColumnType::LongLong, 0);
    let columns = [id.clone(), id.clone()];
    let live = fetched(&Reply::rows(&columns, &[vec![json!(1), json!(2)]]).unwrap()).await;
    // An object keeps one of the two values, so record marks it incomplete.
    let result = result_json(&live, MySqlQueryResult::default());
    assert_eq!(result["rows"], json!([{"id": 2}]));
    let dir = tempfile::tempdir().unwrap();
    let error = replay::rows(&result, dir.path()).await.unwrap_err();
    assert_eq!(error, "replay rows: two columns are named id");
    let error = replay::rows(&json!({"rows": [{"id": 1}]}), dir.path()).await;
    assert_eq!(
        error.unwrap_err(),
        "replay rows: the result has rows but no fields"
    );
    let missing = json!({"rows": [{"x": 1}], "fields": [id]});
    let error = replay::rows(&missing, dir.path()).await.unwrap_err();
    assert_eq!(error, "replay rows: a recorded row has no column id");
    // No rows need no server.
    assert!(
        replay::rows(&json!({"rows": []}), dir.path())
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn flags_are_read_by_the_names_that_sqlx_writes() {
    assert_eq!(types::flags(""), Ok(0));
    assert_eq!(
        types::flags("NOT_NULL | UNSIGNED | NUM"),
        Ok(1 | 32 | 32_768)
    );
    assert_eq!(
        types::flags("PART_KEY"),
        Err("the flag PART_KEY is not known".into())
    );
}

/// A MySQL error keeps its SQLSTATE and its number, so a check for a
/// duplicate key gives the same answer in replay.
#[tokio::test]
async fn an_error_keeps_its_sqlstate_and_number() {
    // The row server refuses a 65th open statement with error 1105.
    let reply = Reply::done(0, 0);
    let (listener, endpoint) = Listener::bind_loopback().unwrap();
    let Endpoint::Tcp(port) = endpoint else {
        unreachable!("loopback has a port");
    };
    let client = async {
        let options = sqlx::mysql::MySqlConnectOptions::new().port(port);
        let mut connection = options.connect().await.unwrap();
        for n in 0..65 {
            let sql = format!("DELETE FROM t WHERE n = {n}");
            if let Err(error) = sqlx::query(&sql).execute(&mut connection).await {
                return error_json(&error);
            }
        }
        unreachable!("the server allows 64 statements");
    };
    let (_, recorded) = tokio::join!(serve(listener, &reply), client);
    assert_eq!(
        (&recorded["code"], &recorded["number"]),
        (&json!("HY000"), &json!(1105))
    );
    let error = Error::from_hook(HookError::Failed(recorded));
    assert_eq!((error.code(), error.number()), (Some("HY000"), Some(1105)));
    assert!(!error.is_unique_violation());
    let duplicate = json!({"code": "23000", "number": 1062, "message": "Duplicate entry"});
    let error = Error::from_hook(HookError::Failed(duplicate));
    assert!(error.is_unique_violation());
    assert_eq!(error.to_string(), "database error 23000: Duplicate entry");
    // A Postgres error has no number, as before.
    let postgres = Error::from_hook(HookError::Failed(json!({"code": "23505", "message": "x"})));
    assert!(postgres.is_unique_violation() && postgres.number().is_none());
}
