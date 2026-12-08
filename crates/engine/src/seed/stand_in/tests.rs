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
        ("date", 1, json!("1971-01-01")),
        (
            "timestamp(3) with time zone",
            31,
            json!("2001-01-01 00:00:00"),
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

fn shop() -> Schema {
    let key = json!({"name": "orders_customer_id_fkey", "columns": ["customer_id"],
        "references": "customers", "referenced": ["id"],
        "definition": "FOREIGN KEY (customer_id) REFERENCES customers(id)"});
    Schema::parse(
        &json!([
            {"name": "customers", "columns": [column("id", "uuid", true),
                column("email", "text", true)],
             "primary_key": ["id"], "unique_keys": [["id"], ["email"]], "sequences": null},
            {"name": "orders", "columns": [column("id", "integer", true),
                column("customer_id", "uuid", true)],
             "primary_key": ["id"], "unique_keys": [["id"]], "sequences": null,
             "foreign_keys": [key]},
        ])
        .to_string(),
    )
    .unwrap()
}

/// A masked `uuid` key: the mask is the stand-in, so equal originals stay
/// equal in the key and in the joined column, and the app's masked query
/// parameter still finds the row. A `uuid` cannot hold the mask, so the
/// seed makes both columns `text`, with the foreign key dropped and made
/// again around the change. Before, the seed failed with "invalid input
/// syntax for type uuid".
#[test]
fn a_masked_uuid_key_and_its_join_become_text_and_keep_the_mask() {
    let fields = json!([{"name": "id", "dataTypeID": 2950}, {"name": "email", "dataTypeID": 25}]);
    let customers = query(
        System::Postgres,
        "SELECT id, email FROM customers",
        json!({"rows": [[MASK, "redacted-ffffffffffffffffffffffffffffffff"]],
               "origins": origins("customers", &["id", "email"]), "fields": fields}),
    );
    let orders = query(
        System::Postgres,
        "SELECT id, customer_id FROM orders",
        json!({"rows": [[5, MASK]], "origins": origins("orders", &["id", "customer_id"])}),
    );
    let capture = capture(vec![customers.clone(), orders]);
    let plan = Recorded::of(&capture).plan(&shop());
    assert_eq!(plan.incomplete, None);
    let steps = [
        "ALTER TABLE \"orders\" DROP CONSTRAINT \"orders_customer_id_fkey\";\n",
        "ALTER TABLE \"customers\" ALTER COLUMN \"id\" TYPE text;\n",
        "ALTER TABLE \"orders\" ALTER COLUMN \"customer_id\" TYPE text;\n",
        "ALTER TABLE \"orders\" ADD CONSTRAINT \"orders_customer_id_fkey\" \
         FOREIGN KEY (customer_id) REFERENCES customers(id);\n",
        &format!(r#""id":"{MASK}""#),
        &format!(r#""customer_id":"{MASK}","id":5"#),
    ];
    let mut at = 0;
    for step in steps {
        let found = plan.sql[at..].find(step);
        assert!(found.is_some(), "{step} after {at} in {}", plan.sql);
        at += found.unwrap_or_default() + step.len();
    }
    // A read of the retyped key gives the `text` OID, and still has the
    // recorded result.
    let (call, mut result) = customers;
    result["ok"]["fields"][0]["dataTypeID"] = json!(25);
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
    assert!(plan.results.same_as_recorded(&live, 0));
}

/// A mask in a column that holds text needs no change, and a column with no
/// mask keeps its type.
#[test]
fn only_a_typed_column_with_a_mask_is_retyped() {
    let read = query(
        System::Postgres,
        "SELECT id, customer_id FROM orders",
        json!({"rows": [[5, "4b0e1b8e-37b5-4a69-9a41-2b1d5b0f6c11"]],
               "origins": origins("orders", &["id", "customer_id"])}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&shop());
    assert!(!plan.sql.contains("TYPE text"), "{}", plan.sql);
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
