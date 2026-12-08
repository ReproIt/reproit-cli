use reproit_record::{Call, Capture, Effect, OperationId, System};
use serde_json::{Value, json};

use super::*;
use crate::seed::{Plan, Recorded, Schema};
use crate::serve::SeededCall;
use crate::test_support::{capture_with, http_input};

#[allow(clippy::needless_pass_by_value)]
fn query(sql: &str, params: Value, result: Value) -> (Call, Value) {
    let params = params.as_array().cloned().unwrap_or_default();
    let call = Call::Database {
        system: System::Mysql,
        sql: sql.into(),
        params,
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

/// The `SCHEMA_QUERY` output of a MySQL 8.4 server for two tables.
fn schema() -> Schema {
    let column = |name: &str, kind: &str, not_null: bool, default: bool| {
        json!({"name": name, "type": kind, "not_null": not_null, "has_default": default,
               "generated": false})
    };
    Schema::parse(
        &json!([
            {"name": "products", "columns": [column("sku", "varchar(20)", true, false),
                column("price", "decimal(10,2)", true, false), column("stock", "int", true, false),
                column("size", "enum('s''x','m')", true, false), column("pic", "varbinary(8)", false, false),
                column("at", "datetime(3)", true, false),
                {"name": "twice", "type": "int", "not_null": false, "has_default": false,
                 "generated": true}],
             "primary_key": ["sku"], "unique_keys": [["sku"]], "sequences": null},
            {"name": "users", "columns": [column("id", "bigint unsigned", true, true),
                column("email", "varchar(80)", true, false), column("name", "text", true, false)],
             "primary_key": ["id"], "unique_keys": [["email"], ["id"]],
             "sequences": [{"column": "id", "sequence": "users"}]},
        ])
        .to_string(),
    )
    .unwrap()
}

/// The `sqlx` columns of a result: a name and a wire type, with no table.
fn sqlx_fields(names: &[&str]) -> Value {
    let field = |name: &&str| json!({"name": name, "type": 253, "flags": 0});
    Value::Array(names.iter().map(field).collect())
}

/// The `mysql2` columns of a result: `orgTable` and `orgName`.
fn mysql2_field(name: &str, table: &str, column: &str) -> Value {
    json!({"name": name, "table": "p", "orgTable": table, "orgName": column, "schema": "app"})
}

fn live(sql: &str, params: Value, result: Value) -> SeededCall {
    let (call, result) = query(sql, params, result);
    SeededCall {
        operation_id: OperationId::startup(),
        seq: 0,
        call,
        result,
    }
}

#[test]
fn mysql_text_reads_in_the_postgres_form() {
    let sql = "SELECT `id`, \"x\" FROM t WHERE a = ? AND b.c = ? LIMIT ?, ?";
    assert_eq!(
        as_postgres(sql),
        "SELECT \"id\" , 'x' FROM t WHERE a = $1 AND b.c = $2 limit $4 offset $3"
    );
    assert_eq!(
        as_postgres("SELECT 1.5 LIMIT 5, 10"),
        "SELECT 1.5 limit 10 offset 5"
    );
    // Text this reader does not know stays as it is.
    for unknown in [
        "SELECT ?? FROM t",
        "SELECT 'a\\'b' FROM t WHERE id = ?",
        "SELECT 1 # note",
        "SELECT 1 -- note",
        "SELECT /* note */ 1",
        "SELECT \"it's\"",
    ] {
        assert_eq!(as_postgres(unknown), unknown);
    }
    // The shared rules bind `id = ?` to the first parameter.
    let bound = crate::seed::keys::bound(&as_postgres("SELECT * FROM t WHERE id = ?"), &[json!(7)]);
    assert_eq!(bound.get("id"), Some(&json!(7)));
}

#[test]
fn origins_come_from_mysql2_columns_or_from_a_plain_one_table_select() {
    let ok = json!({"rows": [], "fields": [mysql2_field("p", "products", "price"),
        mysql2_field("n", "", "")]});
    let found = with_origins("SELECT price AS p, 1 AS n FROM products", &ok);
    assert_eq!(
        found["origins"],
        json!([{"name": "p", "table": "products", "column": "price"},
               {"name": "n", "table": null, "column": null}])
    );
    let origins = |sql: &str, names: &[&str]| {
        let ok = json!({"rows": [], "fields": sqlx_fields(names)});
        with_origins(sql, &ok)["origins"].clone()
    };
    let plain = origins(
        "SELECT `sku`, p.price, COUNT(*) FROM products p WHERE sku = ?",
        &["sku", "price", "COUNT(*)"],
    );
    assert_eq!(
        plain,
        json!([{"name": "sku", "table": "products", "column": "sku"},
               {"name": "price", "table": "products", "column": "price"},
               {"name": "COUNT(*)", "table": null, "column": null}])
    );
    let star = origins(
        "SELECT DISTINCT * FROM products AS p ORDER BY sku",
        &["sku", "price"],
    );
    assert_eq!(
        star[1],
        json!({"name": "price", "table": "products", "column": "price"})
    );
    // An alias, a star with a computed column, and a number are computed.
    for sql in [
        "SELECT price total FROM products",
        "SELECT *, 1 FROM products",
    ] {
        assert_eq!(origins(sql, &["total"])[0]["table"], Value::Null, "{sql}");
    }
    // A join, a subquery, and a table of another database give none.
    for sql in [
        "SELECT a.id FROM products a JOIN users b ON a.sku = b.email",
        "SELECT id FROM products, users",
        "SELECT id FROM (SELECT id FROM users) u",
        "SELECT id FROM other.users",
    ] {
        assert_eq!(origins(sql, &["id"]), Value::Null, "{sql}");
    }
}

/// A one-row insert gives its new ID, and the plan names it by the
/// `AUTO_INCREMENT` column, so the read of that row is left to the replayed
/// insert, and the replayed insert gets the recorded ID.
#[test]
fn a_row_the_capture_inserted_is_not_seeded_and_keeps_its_id() {
    let insert = query(
        "INSERT INTO users (email, name) VALUES (?, ?)",
        json!(["ann@example.com", "Ann"]),
        json!({"rows": [], "rows_affected": 1, "last_insert_id": 7}),
    );
    let read = query(
        "SELECT id, email, name FROM users WHERE id = ?",
        json!([7]),
        json!({"rows": [{"id": 7, "email": "ann@example.com", "name": "Ann"}],
               "fields": sqlx_fields(&["id", "email", "name"])}),
    );
    let other = query(
        "SELECT id, email, name FROM users WHERE id = ?",
        json!([3]),
        json!({"rows": [{"id": 3, "email": "bo@example.com", "name": "Bo"}],
               "fields": sqlx_fields(&["id", "email", "name"])}),
    );
    let plan = Recorded::of(&capture(vec![insert, read, other])).plan(&schema());
    assert_eq!(plan.incomplete, None);
    assert!(!plan.sql.contains("ann@example.com"), "{}", plan.sql);
    assert!(plan.sql.contains("'bo@example.com'"), "{}", plan.sql);
    assert!(
        plan.sql
            .ends_with("COMMIT;\nALTER TABLE `users` AUTO_INCREMENT = 7;\n"),
        "{}",
        plan.sql
    );
    // mysql2 gives the ID in its result header.
    let header = json!({"rows": {"affectedRows": 1, "insertId": 9}, "fields": null});
    let row = with_origins("INSERT INTO `users` (email) VALUES (?)", &header);
    assert_eq!(row["rows"], json!([{"$insert_id": 9}]));
}

#[test]
fn seeded_rows_are_upserted_with_typed_values_and_no_foreign_key_checks() {
    let read = query(
        "SELECT price, stock, pic, at FROM products WHERE sku = ?",
        json!(["MUG-1"]),
        json!({"rows": [{"price": "12.50", "stock": 3, "pic": "\\x00ff",
                         "at": "2024-01-02T03:04:05.006Z"}],
               "fields": sqlx_fields(&["price", "stock", "pic", "at"])}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&schema());
    let expected = "SET SESSION FOREIGN_KEY_CHECKS = 0;\n\
        SET SESSION sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION';\n\
        SET SESSION time_zone = '+00:00';\nSTART TRANSACTION;\n\
        INSERT INTO `products` (`sku`, `price`, `stock`, `size`, `pic`, `at`) VALUES ('MUG-1', \
        '12.50', 3, 's''x', X'00ff', '2024-01-02 03:04:05.006') AS reproit_row ON DUPLICATE KEY \
        UPDATE `price` = reproit_row.`price`, `stock` = reproit_row.`stock`, \
        `pic` = reproit_row.`pic`, `at` = reproit_row.`at`;\nCOMMIT;\n";
    assert_eq!(plan.sql, expected);
    assert_eq!(quote("a\\b'c"), "'a\\\\b''c'");
}

/// The same `incomplete` rules as Postgres: a changed read that a seeded
/// key addresses is proven, one that can reach unread rows is not.
#[test]
fn a_changed_read_is_proven_only_by_a_seeded_key() {
    let read = query(
        "SELECT price, stock FROM products WHERE sku = ?",
        json!(["MUG-1"]),
        json!({"rows": [{"price": "12.50", "stock": 3}],
               "fields": sqlx_fields(&["price", "stock"])}),
    );
    let schema = schema();
    let plan: Plan = Recorded::of(&capture(vec![read])).plan(&schema);
    let rows = json!({"rows": [{"price": "12.50", "stock": 3}],
        "fields": sqlx_fields(&["price", "stock"])});
    let changed = live(
        "SELECT price, stock FROM products WHERE sku = ? LIMIT 1",
        json!(["MUG-1"]),
        rows.clone(),
    );
    assert_eq!(plan.incomplete(&schema, &[changed]), None);
    let other = live(
        "SELECT price, stock FROM products WHERE stock > ?",
        json!([0]),
        rows.clone(),
    );
    let found = plan.incomplete(&schema, &[other]).unwrap();
    assert!(
        found
            .reason
            .contains("rows of products that the capture never read"),
        "{}",
        found.reason
    );
    // A computed column over rows that the capture read in part.
    let count = live(
        "SELECT COUNT(*) FROM products WHERE stock > ?",
        json!([0]),
        json!({"rows": [{"COUNT(*)": 1}], "fields": sqlx_fields(&["COUNT(*)"])}),
    );
    let found = plan.incomplete(&schema, &[count]).unwrap();
    assert!(
        found.reason.contains("a computed column"),
        "{}",
        found.reason
    );
}

#[test]
fn a_typed_zero_fills_each_unread_column_of_a_mysql_type() {
    let zero_of = |kind: &str| {
        let column = Column {
            name: "c".into(),
            type_name: kind.into(),
            not_null: true,
            has_default: false,
            generated: false,
            enum_first: None,
            widen: None,
        };
        zero(&column)
    };
    let cases = [
        ("bigint unsigned", Some("0")),
        ("tinyint(1)", Some("0")),
        ("varchar(20)", Some("''")),
        ("longtext", Some("''")),
        ("varbinary(16)", Some("X''")),
        ("enum('it''s','b')", Some("'it''s'")),
        ("date", Some("'1970-01-01'")),
        ("timestamp", Some("'1970-01-01 00:00:01'")),
        ("time(6)", Some("'00:00:00'")),
        ("json", Some("'{}'")),
        ("geometry", None),
    ];
    for (kind, expected) in cases {
        assert_eq!(zero_of(kind).as_deref(), expected, "{kind}");
    }
}

/// Seeded replay picks one SQL system: the system of the first SQL call.
#[test]
fn a_capture_seeds_the_sql_system_of_its_target_else_its_first() {
    let read = || query("SELECT 1", json!([]), json!({"rows": []}));
    assert_eq!(Recorded::of(&capture(vec![read()])).system, System::Mysql);
    assert_eq!(Recorded::of(&capture(Vec::new())).system, System::Postgres);
    // The startup connects to Postgres first, and the target reads MySQL.
    let connect = Call::Database {
        system: System::Postgres,
        sql: "CONNECT".into(),
        params: Vec::new(),
    };
    let mut both = capture(vec![read()]);
    both.startup.effects = vec![Effect::unkeyed(0, connect, json!({"ok": {}}), None)];
    assert_eq!(Recorded::of(&both).system, System::Mysql);
    // With no SQL call in the target, the first SQL call decides.
    both.target.effects.clear();
    assert_eq!(Recorded::of(&both).system, System::Postgres);
}

/// Decision 293: a read by the UNIQUE email of the row that a recorded
/// insert made reads at most that row, so seeded replay proves it.
#[test]
fn a_read_by_the_unique_email_of_an_inserted_row_is_proven() {
    let insert = query(
        "INSERT INTO users (email, name) VALUES (?, ?)",
        json!(["ann@example.com", "Ann"]),
        json!({"rows": [], "rows_affected": 1, "last_insert_id": 7}),
    );
    let read = query(
        "SELECT email FROM users WHERE id = ?",
        json!([7]),
        json!({"rows": [{"email": "ann@example.com"}], "fields": sqlx_fields(&["email"])}),
    );
    let plan = Recorded::of(&capture(vec![insert, read])).plan(&schema());
    let found = json!({"rows": [{"email": "ann@example.com"}], "fields": sqlx_fields(&["email"])});
    let by_email = |email: &str| {
        live(
            "SELECT email FROM users WHERE email = ?",
            json!([email]),
            found.clone(),
        )
    };
    assert_eq!(
        plan.incomplete(&schema(), &[by_email("ann@example.com")]),
        None
    );
    assert!(
        plan.incomplete(&schema(), &[by_email("bo@example.com")])
            .is_some()
    );
}

/// Decision 296: the MySQL seed widens before its transaction, because
/// `ALTER TABLE` commits. A read whose result differs only in the column
/// width that the seed widened gives its recorded result.
#[test]
fn the_seed_widens_columns_before_its_transaction_and_reads_ignore_the_width() {
    let mut schema = schema();
    let users = schema.tables.get_mut("users").unwrap();
    users.columns[1].widen = Some("MODIFY `email` varchar(128)".into());
    let read = |length: u32, email: &str| {
        let field = json!([{"name": "email", "type": 253, "flags": 0, "max_length": length}]);
        query(
            "SELECT email FROM users WHERE name = ?",
            json!(["Ann"]),
            json!({"rows": [{"email": email}], "fields": field}),
        )
    };
    let plan = Recorded::of(&capture(vec![read(320, "a@example.com")])).plan(&schema);
    let widen = "ALTER TABLE `users` MODIFY `email` varchar(128);\nSTART TRANSACTION;\n";
    assert!(plan.sql.contains(widen), "{}", plan.sql);
    let live = |(call, result): (Call, Value)| SeededCall {
        operation_id: OperationId::try_from("h1".to_owned()).unwrap(),
        seq: 0,
        call,
        result,
    };
    assert_eq!(
        plan.incomplete(&schema, &[live(read(512, "a@example.com"))]),
        None
    );
    let other = plan.incomplete(&schema, &[live(read(512, "b@example.com"))]);
    assert!(other.is_some());
}

/// Decision 304, trial 34: a prefix insert gave `last_insert_id` 4127 in
/// replay, and its read by that ID stopped. The row that a live insert
/// made is made in replay, so the read is proven.
#[test]
fn a_row_that_a_live_insert_made_is_known_by_its_insert_id() {
    let schema = schema();
    let read = query(
        "SELECT id, email FROM users WHERE id = ?",
        json!([1]),
        json!({"rows": [{"id": 1, "email": "a@x"}], "fields": sqlx_fields(&["id", "email"])}),
    );
    let plan = Recorded::of(&capture(vec![read])).plan(&schema);
    let insert = live(
        "INSERT INTO users (email, name) VALUES (?, ?)",
        json!(["b@x", "B"]),
        json!({"rows": [], "rows_affected": 1, "last_insert_id": 4127}),
    );
    let by_id = live(
        "SELECT id, email FROM users WHERE id = ?",
        json!([4127]),
        json!({"rows": [{"id": 4127, "email": "b@x"}], "fields": sqlx_fields(&["id", "email"])}),
    );
    assert_eq!(plan.incomplete(&schema, &[insert, by_id.clone()]), None);
    assert!(plan.incomplete(&schema, &[by_id]).is_some());
}

/// Decision 304, trial 34: an answer with no row says that no row matches.
/// It holds while the read finds no row that the replay did not make, and a
/// seeded row makes it fail.
#[test]
fn an_answer_with_no_row_holds_only_when_the_read_finds_none() {
    let schema = schema();
    let read = query(
        "SELECT id, email FROM users WHERE id = ?",
        json!([1]),
        json!({"rows": [{"id": 1, "email": "a@x"}], "fields": sqlx_fields(&["id", "email"])}),
    );
    let sql = "SELECT id, email FROM users WHERE name = ?";
    let answer = query(sql, json!(["Zed"]), json!({"rows": [], "origins": []}));
    let mut capture = capture(vec![read]);
    let answered = Effect::unkeyed(1, answer.0, answer.1, None).into_answer();
    capture.target.effects.push(answered);
    let plan = Recorded::of(&capture).plan(&schema);
    let search = |rows: Value| {
        let fields = sqlx_fields(&["id", "email"]);
        live(sql, json!(["Zed"]), json!({"rows": rows, "fields": fields}))
    };
    assert_eq!(plan.incomplete(&schema, &[search(json!([]))]), None);
    let seeded = search(json!([{"id": 1, "email": "a@x"}]));
    let found = plan.incomplete(&schema, &[seeded]).unwrap();
    assert!(found.reason.contains("did not make"), "{}", found.reason);
    // Without the answer, the read stops with a file that says that no row
    // matches, and an example row with the value that its filter binds.
    let plan = Recorded::of(&capture_with_first(&capture)).plan(&schema);
    let stop = plan.incomplete(&schema, &[search(json!([]))]).unwrap();
    let example = json!({"id": null, "email": null, "name": "Zed"});
    let none = json!({"ok": {"rows": [], "example": example}});
    assert_eq!(stop.unrecorded.unwrap().found, Some(none));
}

/// `capture` without its answers.
fn capture_with_first(capture: &Capture) -> Capture {
    let mut capture = capture.clone();
    capture.target.effects.retain(|e| !e.is_answer());
    capture
}
