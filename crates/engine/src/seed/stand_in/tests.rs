use reproit_record::{Call, Capture, Effect, OperationId, System};
use serde_json::{Value, json};

use super::*;
use crate::seed::Recorded;
use crate::serve::SeededCall;
use crate::test_support::{capture_with, http_input};

#[allow(clippy::needless_pass_by_value)]
fn query(system: System, sql: &str, result: Value) -> (Call, Value) {
    let call = Call::Database {
        system,
        sql: sql.into(),
        params: Vec::new(),
    };
    (call, json!({ "ok": result }))
}

fn capture(calls: Vec<(Call, Value)>) -> Capture {
    let effects = (calls.into_iter().enumerate())
        .map(|(seq, (call, result))| {
            Effect::unkeyed(u32::try_from(seq).unwrap(), call, result, None)
        })
        .collect();
    capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null)
}

fn origins(table: &str, names: &[&str]) -> Value {
    let origin = |name: &&str| json!({"name": name, "table": table, "column": name});
    Value::Array(names.iter().map(origin).collect())
}

fn column(name: &str, kind: &str, not_null: bool) -> Value {
    json!({"name": name, "type": kind, "not_null": not_null, "has_default": false,
           "generated": false, "enum_first": null})
}

/// Trial 45: a read of customers did not select `email text NOT NULL
/// UNIQUE`. The seed gave both rows the typed zero `''`, so the unique
/// constraint refused the second row and seeded replay failed. Each row now
/// gets its own stand-in, and a column of no unique key keeps its zero.
#[test]
fn two_rows_with_an_unread_unique_column_get_different_stand_ins() {
    let schema = Schema::parse(
        &json!([{"name": "customers", "columns": [column("id", "integer", true),
            column("name", "text", true), column("email", "text", true),
            column("note", "text", true)],
            "primary_key": ["id"], "unique_keys": [["id"], ["email"]], "sequences": null}])
        .to_string(),
    )
    .unwrap();
    let read = query(
        System::Postgres,
        "SELECT id, name FROM customers",
        json!({"rows": [[1, "Ann"], [2, "Bo"]], "origins": origins("customers", &["id", "name"])}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&schema);
    assert_eq!(plan.incomplete, None);
    let first = r#"{"email":"reproit-stand-in-1","id":1,"name":"Ann","note":""}"#;
    let second = r#"{"email":"reproit-stand-in-2","id":2,"name":"Bo","note":""}"#;
    assert!(plan.sql.contains(first), "{}", plan.sql);
    assert!(plan.sql.contains(second), "{}", plan.sql);
    // A stand-in only fills a new row: it never replaces a startup value.
    assert!(!plan.sql.contains(r#""email" = EXCLUDED"#), "{}", plan.sql);
}

/// A stand-in never takes a value that another seeded row of the column
/// holds, and each form gives a value of its type.
#[test]
fn stand_ins_skip_held_values_and_keep_the_column_type() {
    let schema = Schema::parse(
        &json!([{"name": "codes", "columns": [column("id", "integer", true),
            column("code", "smallint", true)],
            "primary_key": ["id"], "unique_keys": [["code"]], "sequences": null}])
        .to_string(),
    )
    .unwrap();
    let mut seeded = Rows::new();
    let rows = seeded.entry("codes".into()).or_default();
    let row = |value: Value| value.as_object().unwrap().clone();
    rows.insert(vec!["1".into()], row(json!({"id": 1, "code": 1})));
    rows.insert(vec!["2".into()], row(json!({"id": 2})));
    let stand_ins = unread(&schema, &seeded, postgres_form);
    assert_eq!(stand_ins["codes"][&vec!["2".to_owned()]]["code"], json!(2));
    let cases = [
        ("uuid", 1, json!("00000000-0000-4000-8000-000000000001")),
        ("date", 1, json!("1971-07-01")),
        (
            "timestamp(3) with time zone",
            31,
            json!("2001-07-01 12:00:00"),
        ),
        ("inet", 258, json!("10.0.1.2")),
        ("cidr", 1, json!("10.0.0.1")),
        ("bytea", 1, json!("\\x0000000000000001")),
        ("character varying(20)", 3, json!("reproit-stand-in-3")),
        ("numeric(3,1)", 99, json!(99)),
    ];
    for (kind, n, expected) in cases {
        assert_eq!(nth(postgres_form(kind), n), Some(expected), "{kind} {n}");
    }
    // Past the range of the type there is no stand-in, so the zero stays.
    assert_eq!(nth(postgres_form("smallint"), 40_000), None);
    assert_eq!(nth(postgres_form("numeric(3,1)"), 100), None);
    assert_eq!(nth(postgres_form("date"), 8000), None);
    assert_eq!(nth(postgres_form("boolean"), 1), None);
}

const MASK: &str = "redacted-0123456789abcdef0123456789abcdef";
const OTHER: &str = "redacted-ffffffffffffffffffffffffffffffff";
const EMAIL: &str = "redacted-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@redacted.invalid";

fn shop() -> Schema {
    Schema::parse(
        &json!([
            {"name": "customers", "columns": [column("id", "uuid", true),
                column("email", "text", true), column("born", "date", false)],
             "primary_key": ["id"], "unique_keys": [["id"], ["email"]], "sequences": null},
            {"name": "orders", "columns": [column("id", "integer", true),
                column("customer_id", "uuid", true)],
             "primary_key": ["id"], "unique_keys": [["id"]], "sequences": null},
        ])
        .to_string(),
    )
    .unwrap()
}

fn shop_reads() -> (Capture, (Call, Value)) {
    let fields = json!([{"name": "id", "dataTypeID": 2950}, {"name": "email", "dataTypeID": 25},
        {"name": "born", "dataTypeID": 1082}]);
    let customers = query(
        System::Postgres,
        "SELECT id, email, born FROM customers",
        // The Node.js SDK tags a date, and a rule masks the value in the tag.
        json!({"rows": [[MASK, EMAIL, {"$date_ms": OTHER}]],
               "origins": origins("customers", &["id", "email", "born"]), "fields": fields}),
    );
    let orders = query(
        System::Postgres,
        "SELECT id, customer_id FROM orders",
        json!({"rows": [[5, MASK]], "origins": origins("orders", &["id", "customer_id"])}),
    );
    (capture(vec![customers.clone(), orders]), customers)
}

/// Decision 325: a masked `uuid` key and a masked `date` keep their types.
/// One mask gets one stand-in, in the key and in the joined column, so the
/// join and the foreign key hold with no change to the schema. A mask in a
/// text column stays, unless a typed column holds the same mask. Before, the
/// seed made both `uuid` columns `text` and dropped the foreign key.
#[test]
fn a_masked_uuid_key_and_its_join_get_one_typed_stand_in() {
    let (capture, customers) = shop_reads();
    let plan = Recorded::of(&capture).plan(&shop());
    assert_eq!(plan.incomplete, None);
    let key = "00000000-0000-4000-8000-000000000001";
    for row in [
        format!(r#"{{"born":"1972-07-01","email":"{EMAIL}","id":"{key}"}}"#),
        format!(r#"{{"customer_id":"{key}","id":5}}"#),
    ] {
        assert!(plan.sql.contains(&row), "{row} in {}", plan.sql);
    }
    for change in ["TYPE text", "DROP CONSTRAINT", MASK] {
        assert!(!plan.sql.contains(change), "{change} in {}", plan.sql);
    }
    // The SDK binds the stand-in in place of the masked parameter.
    let parameters = plan.stand_ins.parameters();
    assert_eq!(parameters.get(MASK).map(String::as_str), Some(key));
    assert_eq!(
        parameters.get(OTHER).map(String::as_str),
        Some("1972-07-01")
    );
    // A read of the key gives the stand-in, and still has the recorded result.
    let (call, mut result) = customers;
    let row = &mut result["ok"]["rows"][0];
    (row[0], row[2]) = (json!(key), json!({"$date_ms": 78_789_600_000_i64}));
    let operation = capture
        .operations()
        .find(|o| o.id != OperationId::startup());
    let operation_id = operation.unwrap().id.clone();
    let live = SeededCall {
        operation_id,
        seq: 0,
        call,
        result,
    };
    assert!(plan.results.same_as_recorded(&live, 0, &plan.stand_ins));
    assert!(
        !plan
            .results
            .same_as_recorded(&live, 0, &StandIns::default())
    );
}

/// Replay reads a stand-in as its mask only where the recording holds that
/// mask: as text or a number, and a date on its day or a day next to it.
#[test]
fn a_stand_in_reads_as_its_mask_only_in_the_place_of_the_mask() {
    let plan = Recorded::of(&shop_reads().0).plan(&shop());
    let recorded = json!({"id": MASK, "born": OTHER, "count": 1, "other": MASK});
    let key = "00000000-0000-4000-8000-000000000001";
    let mut live = json!({"id": key.to_uppercase(), "born": "1972-06-30T22:00:00.000Z",
        "count": 1, "other": "00000000-0000-4000-8000-000000000002"});
    plan.stand_ins.adopt(&recorded, &mut live);
    let expected = json!({"id": MASK, "born": OTHER, "count": 1,
        "other": "00000000-0000-4000-8000-000000000002"});
    assert_eq!(live, expected);
    let mut far = json!({"born": "1972-07-05"});
    plan.stand_ins.adopt(&recorded, &mut far);
    assert_eq!(far, json!({"born": "1972-07-05"}));
}

/// A mask in a column that holds text needs no stand-in, and a typed column
/// with no mask keeps its value.
#[test]
fn only_a_mask_in_a_typed_column_gets_a_stand_in() {
    let read = query(
        System::Postgres,
        "SELECT id, email FROM customers",
        json!({"rows": [["4b0e1b8e-37b5-4a69-9a41-2b1d5b0f6c11", MASK]],
               "origins": origins("customers", &["id", "email"])}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&shop());
    assert_eq!(plan.stand_ins, StandIns::default());
    assert!(plan.sql.contains(MASK), "{}", plan.sql);
}

/// Decision 325: a masked MySQL `INT` key with a foreign key join and a
/// masked `DATE` get stand-ins of their types, with no change to the
/// schema. Before, the seed stopped with "Incorrect integer value".
#[test]
fn a_masked_mysql_int_key_and_date_get_typed_stand_ins() {
    let schema = Schema::parse(
        &json!([
            {"name": "accounts", "columns": [column("id", "int", true),
                column("opened", "date", false)],
             "primary_key": ["id"], "unique_keys": [["id"]], "sequences": null},
            {"name": "payments", "columns": [column("id", "int", true),
                column("account_id", "int", true)],
             "primary_key": ["id"], "unique_keys": [["id"]], "sequences": null},
        ])
        .to_string(),
    )
    .unwrap();
    let field = |table: &str, name: &str| json!({"name": name, "table": table, "orgTable": table, "orgName": name, "schema": "app"});
    let accounts = query(
        System::Mysql,
        "SELECT id, opened FROM accounts",
        json!({"rows": [[MASK, OTHER], [1, "2020-01-02"]],
               "fields": [field("accounts", "id"), field("accounts", "opened")]}),
    );
    let payments = query(
        System::Mysql,
        "SELECT id, account_id FROM payments",
        json!({"rows": [[7, MASK]],
               "fields": [field("payments", "id"), field("payments", "account_id")]}),
    );
    let plan = Recorded::of(&capture(vec![accounts, payments])).plan(&schema);
    assert_eq!(plan.incomplete, None);
    // 1 is held by a recorded row, so the first stand-in is 2.
    let rows = [
        "VALUES (2, '1973-07-01')",
        "VALUES (1, '2020-01-02')",
        "VALUES (7, 2)",
    ];
    for values in rows {
        assert!(plan.sql.contains(values), "{values} in {}", plan.sql);
    }
    assert!(
        !plan.sql.contains(MASK) && !plan.sql.contains("MODIFY"),
        "{}",
        plan.sql
    );
}

/// The MySQL seed gives an unread unique column a stand-in for each row too.
#[test]
fn mysql_rows_with_an_unread_unique_column_get_different_stand_ins() {
    let schema = Schema::parse(
        &json!([{"name": "users", "columns": [column("id", "bigint unsigned", true),
            column("email", "varchar(80)", true)],
            "primary_key": ["id"], "unique_keys": [["email"], ["id"]], "sequences": null}])
        .to_string(),
    )
    .unwrap();
    let field = |name: &str| {
        json!({"name": name, "table": "users", "orgTable": "users", "orgName": name,
               "schema": "app"})
    };
    let read = query(
        System::Mysql,
        "SELECT id FROM users",
        json!({"rows": [[1], [2]], "fields": [field("id")]}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&schema);
    assert_eq!(plan.incomplete, None);
    for n in [1, 2] {
        let values = format!("VALUES ({n}, 'reproit-stand-in-{n}')");
        assert!(plan.sql.contains(&values), "{}", plan.sql);
    }
    // MySQL 8.4 refused the bare `id` = `id` as ambiguous with the row alias.
    let kept = "ON DUPLICATE KEY UPDATE `users`.`id` = `users`.`id`;";
    assert!(plan.sql.contains(kept), "{}", plan.sql);
}
