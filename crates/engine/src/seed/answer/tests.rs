//! Adoption trial 42 (decision 314): a fix changed a count over rows that the
//! capture never read. Seeded replay stops at the read, and its answer is the
//! result of the read.

use reproit_record::{Effect, End, OperationId};

use super::super::*;
use super::computed;
use crate::matcher::Matcher;
use crate::serve::SeededCall;
use crate::test_support::{capture_with, http_input};

const COUNT: &str = "SELECT count(*)::int AS customer_count FROM customers WHERE id=$1 AND \
                     active=false";
const FIXED: &str = "SELECT count(*)::int AS customer_count FROM customers WHERE id=$1 AND \
                     active=true";

fn call(system: System, sql: &str) -> Call {
    let params = vec![json!("1")];
    let (system, sql) = (system, sql.to_owned());
    Call::Database {
        system,
        sql,
        params,
    }
}

/// `pg`'s result of the count: one computed column of type `int4`.
fn counted(count: i64) -> Value {
    json!({"command": "SELECT", "rowCount": 1, "rows": [{"customer_count": count}],
        "fields": [{"name": "customer_count", "dataTypeID": 23}],
        "origins": [{"name": "customer_count", "table": null, "column": null}]})
}

fn schema() -> Schema {
    let column = |name: &str, kind: &str| {
        json!({"name": name, "type": kind, "not_null": true, "has_default": false,
               "generated": false, "enum_first": null})
    };
    let customers = json!({"name": "customers", "primary_key": ["id"], "unique_keys": [["id"]],
        "columns": [column("id", "bigint"), column("active", "boolean")], "sequences": null});
    Schema::parse(&json!([customers]).to_string()).unwrap()
}

fn capture(effects: Vec<Effect>) -> Capture {
    capture_with(
        http_input("GET", "/customers/1/summary", Value::Null),
        effects,
        Value::Null,
    )
}

#[test]
fn a_computed_read_stops_and_takes_its_result_as_an_answer() {
    let recorded = Effect::new(0, call(System::Postgres, COUNT), json!({"ok": counted(0)}));
    let mut capture = capture(vec![recorded]);
    let schema = schema();
    let fixed = call(System::Postgres, FIXED);
    let live = SeededCall {
        operation_id: capture.target.id.clone(),
        seq: 1,
        call: fixed.clone(),
        result: json!({"ok": counted(0)}),
    };
    let plan = Recorded::of(&capture).plan(&schema);
    let stop = plan.incomplete(&schema, &[live]).unwrap();
    assert!(
        stop.reason.contains("a computed column over customers"),
        "{}",
        stop.reason
    );
    let stop = stop.unrecorded.expect("the stop names the read");
    assert_eq!(stop.call, fixed);
    let Some(Unread::Result(template)) = &stop.unread else {
        panic!("the read takes its result: {:?}", stop.unread);
    };
    assert_eq!(
        result_columns(template),
        [("customer_count".to_owned(), Some("number"))]
    );

    // A wrong shape is refused: an unknown or missing column, another type.
    let refused =
        |rows: Value| answer_result(template, &fixed, &json!({"ok": {"rows": rows}})).unwrap_err();
    assert!(refused(json!([{"count": 1}])).contains("no column count"));
    assert!(refused(json!([{}])).contains("no value for the column customer_count"));
    let typed = refused(json!([{"customer_count": "1"}]));
    assert!(typed.contains("customer_count holds a number"), "{typed}");
    let write = call(
        System::Postgres,
        "UPDATE customers SET active = true WHERE id = $1",
    );
    assert!(answer_result(template, &write, &json!({"ok": {"rows": []}})).is_err());

    // The answer is the live result with the answered rows.
    let answer = json!({"ok": {"rows": [{"customer_count": 1}]}});
    let stored = answer_result(template, &fixed, &answer).unwrap();
    assert_eq!(stored, json!({"ok": counted(1)}));
    let mut effect = Effect::new(1, fixed.clone(), Value::Null);
    effect.end = End::Answer { result: stored };
    assert!(serves(&effect));
    capture.target.effects.push(effect);

    // Served from the capture, never seed state.
    let served = Served::of(&capture).unwrap();
    assert!(served.holds(capture.target.id.as_str(), &fixed));
    assert!(!served.holds(OperationId::STARTUP, &fixed));
    assert!(Recorded::of(&capture).answered.is_empty());
    let mut matcher = Matcher::new(&capture);
    let (_, result) = matcher.answer(&capture.target.id, &fixed).unwrap();
    assert_eq!(result["ok"]["rows"], json!([{"customer_count": 1}]));
}

/// A rows answer of a read with no computed column stays seed state.
#[test]
fn a_rows_answer_is_not_served() {
    let read = call(System::Postgres, "SELECT id FROM customers WHERE id = $1");
    let rows = json!({"ok": {"rows": [{"id": 1}],
        "origins": [{"name": "id", "table": "customers", "column": "id"}]}});
    let mut effect = Effect::new(0, read, Value::Null);
    effect.end = End::Answer { result: rows };
    assert!(!serves(&effect));
    assert!(Served::of(&capture(vec![effect])).is_none());
}

/// MySQL through `sqlx`: the result names no table, so `COUNT(*)` is computed.
#[test]
fn a_computed_mysql_read_takes_its_result_too() {
    let sql = "SELECT COUNT(*) AS customer_count FROM customers WHERE id = ? AND active = 1";
    let fixed = call(System::Mysql, sql);
    let live = json!({"rows": [{"customer_count": 0}], "rows_affected": 1,
        "last_insert_id": 0, "fields": [{"name": "customer_count", "type": 8, "flags": 0}]});
    let template = ok_of(&fixed, &json!({"ok": live})).into_owned();
    assert!(computed(&template));
    let answer = json!({"ok": {"rows": [{"customer_count": 1}]}});
    let stored = answer_result(&template, &fixed, &answer).unwrap();
    assert_eq!(stored["ok"]["rows_affected"], 1);
    let mut effect = Effect::new(0, fixed, Value::Null);
    effect.end = End::Answer { result: stored };
    assert!(serves(&effect));
    let wrong = json!({"ok": {"rows": [{"customer_count": true}]}});
    let call = &effect.call;
    assert!(
        answer_result(&template, call, &wrong)
            .unwrap_err()
            .contains("holds a number")
    );
}
