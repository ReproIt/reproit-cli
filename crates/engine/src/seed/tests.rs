use reproit_record::{Effect, OperationId};

use super::*;
use crate::test_support::{capture_with, http_input};

#[allow(clippy::needless_pass_by_value)]
fn query(sql: &str, params: Value, result: Value) -> (Call, Value) {
    let params = params.as_array().cloned().unwrap_or_default();
    (
        Call::Database {
            sql: sql.into(),
            params,
        },
        json!({ "ok": result }),
    )
}

#[allow(clippy::needless_pass_by_value)]
fn cache(command: &str, args: &[&str], reply: Value) -> (Call, Value) {
    let args = args.iter().map(|a| json!(a)).collect();
    (
        Call::Cache {
            command: command.into(),
            args,
        },
        json!({ "ok": reply }),
    )
}

fn origin(name: &str, table: Option<&str>) -> Value {
    json!({"name": name, "table": table, "column": table.map(|_| name)})
}

fn capture(calls: Vec<(Call, Value)>) -> Capture {
    let effects = (calls.into_iter().enumerate())
        .map(|(seq, (call, result))| Effect::unkeyed(u32::try_from(seq).unwrap(), call, result))
        .collect();
    capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null)
}

fn schema() -> Schema {
    schema_with(false)
}

fn schema_with(shape_not_null: bool) -> Schema {
    let column = |name: &str, kind: &str, not_null: bool, default: bool| {
        json!({"name": name, "type": kind, "not_null": not_null, "has_default": default,
               "generated": false, "enum_first": null})
    };
    Schema::parse(
        &json!([
            {"name": "items", "columns": [column("id", "bigint", true, true),
                column("name", "text", true, false), column("stock", "integer", true, false),
                column("note", "point", false, false)],
             "primary_key": ["id"], "unique_keys": [["id"]],
             "sequences": [{"column": "id", "sequence": "public.items_id_seq"}]},
            {"name": "users", "columns": [column("id", "bigint", true, true),
                column("email", "text", true, false), column("name", "text", true, false),
                column("shape", "point", shape_not_null, false)],
             "primary_key": ["id"], "unique_keys": [["id"], ["email"]], "sequences": null},
        ])
        .to_string(),
    )
    .unwrap()
}

fn items_read() -> (Call, Value) {
    let rows =
        json!([{"id": 1, "name": "widget", "stock": 4}, {"id": 2, "name": "gizmo", "stock": 0}]);
    let origins = json!([
        origin("id", Some("items")),
        origin("name", Some("items")),
        origin("stock", Some("items"))
    ]);
    query(
        "SELECT id, name, stock FROM items WHERE id <= $1",
        json!([2]),
        json!({"rows": rows, "origins": origins, "server_version_num": 160_004}),
    )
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

/// Regression (step 13 acceptance): a capture that registered user 474
/// and then read it seeded the row, so the replayed `INSERT` made user
/// 475 and the login signed a token for the wrong user.
#[test]
fn a_row_the_capture_inserted_is_not_seeded() {
    let inserted = query(
        "INSERT INTO items (name, stock) VALUES ($1, $2) RETURNING id",
        json!(["widget", 4]),
        json!({"rows": [{"id": "474"}], "origins": [origin("id", Some("items"))]}),
    );
    let read = query(
        "SELECT id, name, stock FROM items WHERE id = $1",
        json!([474]),
        json!({"rows": [[474, "widget", 4]], "origins": [origin("id", Some("items")),
               origin("name", Some("items")), origin("stock", Some("items"))]}),
    );
    let plan = Recorded::of(&capture(vec![inserted, read.clone()])).plan(&schema());
    assert!(!plan.sql.contains(r#""id":474"#), "{}", plan.sql);
    // The replayed insert gets the recorded ID.
    assert!(
        plan.sql
            .contains("SELECT setval('public.items_id_seq', 474, false);"),
        "{}",
        plan.sql
    );
    // A replayed read of the inserted row by a parameter of the insert
    // finds the row the replayed insert makes.
    let by_name = live(
        "SELECT id FROM items WHERE name = $1",
        json!(["widget"]),
        json!({"rows": [[474]], "origins": [origin("id", Some("items"))]}),
    );
    let mut unique_name = schema();
    let items = unique_name.tables.get_mut("items").unwrap();
    items
        .unique_keys
        .get_or_insert_with(Vec::new)
        .push(vec!["name".into()]);
    assert_eq!(plan.incomplete(&unique_name, &[by_name]), None);
    // A row read with no insert before it is still seeded.
    let plan = Recorded::of(&capture(vec![read])).plan(&schema());
    assert!(plan.sql.contains(r#""id":474"#), "{}", plan.sql);
}

#[test]
fn reads_become_upserts_with_zeros_and_sequences() {
    let user = query(
        "SELECT id, email FROM users WHERE email = $1",
        json!(["a@example.test"]),
        json!({"rows": [[7, "a@example.test"]],
               "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
    );
    let written = query(
        "UPDATE items SET stock = 9 WHERE id = 1 RETURNING stock",
        json!([]),
        json!({"rows": [{"stock": 9}], "origins": [origin("stock", Some("items"))]}),
    );
    let recorded = Recorded::of(&capture(vec![items_read(), written, user]));
    assert_eq!(recorded.major, Some(16));
    let plan = recorded.plan(&schema());
    assert!(
        plan.sql.contains(r#"{"id":1,"name":"widget","stock":4}"#),
        "{}",
        plan.sql
    );
    assert!(
        !plan.sql.contains(r#""stock":9"#),
        "a written row is not initial state"
    );
    assert!(
        plan.sql
            .contains(r#"ON CONFLICT ("id") DO UPDATE SET "name" = EXCLUDED."name""#)
    );
    assert!(
        plan.sql
            .contains("setval('public.items_id_seq', max(\"id\"))")
    );
    // A NOT NULL column with no default gets a typed zero.
    assert!(
        plan.sql
            .contains(r#"{"email":"a@example.test","id":7,"name":""}"#)
    );
    assert_eq!(plan.incomplete, None);
    // A NOT NULL column with no default and no zero cannot be written.
    let strict = recorded.plan(&schema_with(true));
    assert!(strict.incomplete.unwrap().contains("users.shape"));
}

#[test]
fn seeded_rows_and_keys_hold_their_limit() {
    let rows = |count: usize| {
        let rows: Vec<Value> = (0..count).map(|id| json!([id, "n", 1])).collect();
        let origins = json!([
            origin("id", Some("items")),
            origin("name", Some("items")),
            origin("stock", Some("items"))
        ]);
        Recorded::of(&capture(vec![query(
            "SELECT id, name, stock FROM items",
            json!([]),
            json!({"rows": rows, "origins": origins}),
        )]))
    };
    assert_eq!(rows(SEEDED_ROWS).plan(&schema()).incomplete, None);
    let above = rows(SEEDED_ROWS + 1).plan(&schema());
    assert!(above.incomplete.unwrap().contains("above the seeded limit"));
}

#[test]
fn first_cache_reads_are_written_and_writes_are_left_to_replay() {
    let recorded = Recorded::of(&capture(vec![
        cache("GET", &["session:1"], json!("7")),
        cache("SET", &["summary", "{}"], json!("OK")),
        cache("GET", &["summary"], json!("{}")),
        cache("GET", &["missing"], Value::Null),
        cache("HGETALL", &["prefs"], json!({"theme": "dark \"x\""})),
    ]));
    let plan = recorded.plan(&Schema::default());
    assert_eq!(
        plan.redis,
        "\"SET\" \"session:1\" \"7\"\n\"HSET\" \"prefs\" \"theme\" \"dark \\\"x\\\"\"\n"
    );
}

#[test]
fn live_calls_must_stay_within_what_the_capture_read() {
    let schema = schema();
    let user = query(
        "SELECT id, email FROM users WHERE id = $1",
        json!([7]),
        json!({"rows": [{"id": 7, "email": "a@example.test"}],
               "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
    );
    let plan = Recorded::of(&capture(vec![items_read(), user])).plan(&schema);
    let stock = json!({"rows": [], "origins": [origin("stock", Some("items"))]});
    let fine = [
        live(
            "UPDATE items SET stock = stock - $1 WHERE id = $2 AND stock >= $1 RETURNING stock",
            json!([1, 1]),
            stock.clone(),
        ),
        live(
            "SELECT id FROM users WHERE email = $1",
            json!(["a@example.test"]),
            json!({"rows": []}),
        ),
        live(
            "INSERT INTO items (name, stock) VALUES ($1, $2)",
            json!(["x", 1]),
            json!({"rows": []}),
        ),
    ];
    assert_eq!(plan.incomplete(&schema, &fine), None);
    let missing = live("SELECT stock FROM items WHERE id = $1", json!([3]), stock);
    assert!(
        plan.incomplete(&schema, &[missing])
            .unwrap()
            .reason
            .contains("never read")
    );
    let sum = live(
        "SELECT sum(stock) FROM items",
        json!([]),
        json!({"rows": [{"sum": 4}], "origins": [origin("sum", None)]}),
    );
    assert!(
        plan.incomplete(&schema, std::slice::from_ref(&sum))
            .unwrap()
            .reason
            .contains("computed column")
    );
    let unread = live(
        "SELECT id, name FROM users WHERE id = $1",
        json!([7]),
        json!({"rows": [{"id": 7, "name": ""}], "origins": [origin("id", Some("users")), origin("name", Some("users"))]}),
    );
    assert!(
        plan.incomplete(&schema, &[unread])
            .unwrap()
            .reason
            .contains("users.name")
    );
    // A table that a query read in full is known in full.
    let all = query(
        "SELECT id, name, stock FROM items ORDER BY id",
        json!([]),
        json!({"rows": [], "origins": [origin("id", Some("items"))]}),
    );
    let full = Recorded::of(&capture(vec![all])).plan(&schema);
    assert_eq!(full.incomplete(&schema, &[sum]), None);
}

/// Decision 178: the read where seeded replay stopped takes rows of its
/// table. They become seed rows, so the same read is then complete.
#[test]
fn answered_rows_are_seeded_and_complete_the_read() {
    let schema = schema();
    let mut recorded = capture(vec![items_read()]);
    let stock = json!({"rows": [{"stock": 7}], "origins": [origin("stock", Some("items"))]});
    let new_read = live("SELECT stock FROM items WHERE id = $1", json!([3]), stock);
    let plan = Recorded::of(&recorded).plan(&schema);
    let stopped = plan
        .incomplete(&schema, std::slice::from_ref(&new_read))
        .unwrap();
    let unrecorded = stopped.unrecorded.unwrap();
    assert_eq!(unrecorded.table.as_ref().unwrap().name, "items");
    let table = unrecorded.table.unwrap();
    let rows = json!({"ok": {"rows": [{"id": 3, "name": "bolt", "stock": 7}]}});
    let stored = answer_rows(&recorded, &table, &new_read.call, &rows).unwrap();
    assert_eq!(stored["ok"]["origins"][0]["table"], "items");
    let mut effect = Effect::new(1, new_read.call.clone(), stored);
    effect.answered = true;
    recorded.target.effects.push(effect);
    let plan = Recorded::of(&recorded).plan(&schema);
    assert!(
        plan.sql.contains(r#"{"id":3,"name":"bolt","stock":7}"#),
        "{}",
        plan.sql
    );
    assert_eq!(plan.incomplete(&schema, &[new_read]), None);
}

#[test]
fn answered_rows_never_hide_a_recorded_row_and_fit_the_table() {
    let schema = schema();
    let user = query(
        "SELECT id, email FROM users WHERE id = $1",
        json!([7]),
        json!({"rows": [[7, "a@example.test"]],
               "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
    );
    let recorded = capture(vec![items_read(), user]);
    let read = |sql: &str, param: Value| query(sql, json!([param]), json!({})).0;
    let answer = |table: &str, call: &Call, rows: Value| {
        let table = &schema.tables[table];
        answer_rows(&recorded, table, call, &json!({"ok": {"rows": rows}})).unwrap_err()
    };
    let by_id = read("SELECT stock FROM items WHERE id = $1", json!(1));
    let hides = answer("items", &by_id, json!([{"id": 1, "name": "x", "stock": 0}]));
    assert!(hides.contains("never hides a recorded row"), "{hides}");
    // A unique key other than the primary key also counts.
    let by_email = read(
        "SELECT id FROM users WHERE email = $1",
        json!("a@example.test"),
    );
    let hides = answer(
        "users",
        &by_email,
        json!([{"id": 8, "email": "a@example.test"}]),
    );
    assert!(hides.contains("never hides a recorded row"), "{hides}");
    let by_id = read("SELECT stock FROM items WHERE id = $1", json!(3));
    let unknown = answer("items", &by_id, json!([{"id": 3, "colour": "red"}]));
    assert!(unknown.contains("items has no column colour"), "{unknown}");
    let keyless = answer("items", &by_id, json!([{"name": "bolt"}]));
    assert!(keyless.contains("primary key column id"), "{keyless}");
    let elsewhere = answer("items", &by_id, json!([{"id": 4, "name": "bolt"}]));
    assert!(elsewhere.contains("that the query asks for"), "{elsewhere}");
    let twice = answer("items", &by_id, json!([{"id": 3}, {"id": 3}]));
    assert!(twice.contains("never hides"), "{twice}");
    let write = read("UPDATE items SET stock = 0 WHERE id = $1", json!(3));
    let write = answer("items", &write, json!([{"id": 3}]));
    assert!(write.contains("a write takes no answer"), "{write}");
    // Seeding refuses a row that would hide a recorded one, also when
    // the capture was edited by hand.
    let mut edited = recorded.clone();
    let rows = json!({"ok": {"rows": [{"id": 1, "name": "x"}],
        "origins": [origin("id", Some("items")), origin("name", Some("items"))]}});
    let mut effect = Effect::new(2, by_id, rows);
    effect.answered = true;
    edited.target.effects.push(effect);
    let plan = Recorded::of(&edited).plan(&schema);
    assert!(
        plan.incomplete
            .unwrap()
            .contains("never hides a recorded row")
    );
    assert!(!plan.sql.contains(r#""name":"x""#), "{}", plan.sql);
}

#[test]
fn filters_that_cut_nothing_still_read_in_full() {
    let full = |sql: &str, params: Value, rows: usize| {
        let words = words(sql);
        !is_filtered(&words, params.as_array().unwrap(), rows)
    };
    let prisma = r#"SELECT "public"."items"."id" FROM "public"."items" WHERE 1=1 ORDER BY "public"."items"."id" ASC OFFSET $1"#;
    assert!(full(prisma, json!(["0"]), 2));
    assert!(!full(prisma, json!(["5"]), 2));
    assert!(full("SELECT id FROM items LIMIT $1", json!([10]), 2));
    assert!(!full("SELECT id FROM items LIMIT $1", json!([2]), 2));
    assert!(!full("SELECT id FROM items LIMIT 2", json!([]), 2));
    assert!(!full(
        r#"SELECT id FROM items WHERE ("id" = $1 AND 1=1)"#,
        json!([1]),
        1
    ));
    assert!(!full(
        "SELECT id FROM items i JOIN users u ON u.id = i.id",
        json!([]),
        1
    ));
    assert!(full("SELECT id, name FROM items ORDER BY id", json!([]), 0));
}

#[test]
fn values_take_the_form_postgres_reads() {
    assert_eq!(
        seed_value(&json!({"$date_ms": 1_700_000_000_123_i64})),
        json!("2023-11-14T22:13:20.123Z")
    );
    assert_eq!(
        seed_value(&json!({"$date_ms": -1})),
        json!("1969-12-31T23:59:59.999Z")
    );
    assert_eq!(seed_value(&json!({"$bytes": "AAE="})), json!("\\x0001"));
    assert_eq!(
        key_text(&json!({"$bigint": "9007199254740993"})).unwrap(),
        "9007199254740993"
    );
    assert_eq!(
        words("select \"Items\".x from t where y = 'a''where'"),
        ["select", "items", ".x", "from", "t", "where", "y"]
    );
}

fn products() -> Schema {
    let column = |name: &str, kind: &str| {
        json!({"name": name, "type": kind, "not_null": true, "has_default": false,
               "generated": false, "enum_first": null})
    };
    Schema::parse(
        &json!([{"name": "products",
            "columns": [column("sku", "text"), column("name", "text"),
                column("price_cents", "integer")],
            "primary_key": ["sku"], "unique_keys": [["sku"]], "sequences": null}])
        .to_string(),
    )
    .unwrap()
}

fn as_live((call, result): (Call, Value)) -> SeededCall {
    SeededCall {
        operation_id: OperationId::startup(),
        seq: 0,
        call,
        result,
    }
}

/// Trial 12: a read by the primary key that does not select the key gave
/// rows that seeded replay could not place, so every seeded check of the
/// capture was `incomplete`. The parameter bound by `sku = $1` is the key.
#[test]
fn a_row_read_by_its_key_without_the_key_is_seeded_by_the_parameter() {
    let schema = products();
    let price = || {
        query(
            "SELECT price_cents FROM products WHERE sku = $1",
            json!(["A-1"]),
            json!({"rows": [{"price_cents": 1500}],
                   "origins": [origin("price_cents", Some("products"))]}),
        )
    };
    let plan = Recorded::of(&capture(vec![price()])).plan(&schema);
    assert!(
        plan.sql
            .contains(r#"{"name":"","price_cents":1500,"sku":"A-1"}"#),
        "{}",
        plan.sql
    );
    assert_eq!(plan.incomplete(&schema, &[as_live(price())]), None);
    // A column that no read returned still holds a typed zero, also when
    // the live row does not return its key.
    let name = live(
        "SELECT name FROM products WHERE sku = $1",
        json!(["A-1"]),
        json!({"rows": [{"name": ""}], "origins": [origin("name", Some("products"))]}),
    );
    let reason = plan.incomplete(&schema, &[name]).unwrap().reason;
    assert!(reason.contains("products.name"), "{reason}");
    // An OR can let a row through without the key, so it binds nothing.
    let either = query(
        "SELECT price_cents FROM products WHERE sku = $1 OR name = $2",
        json!(["A-1", "Mug"]),
        json!({"rows": [{"price_cents": 1500}],
               "origins": [origin("price_cents", Some("products"))]}),
    );
    let plan = Recorded::of(&capture(vec![either])).plan(&schema);
    assert!(!plan.sql.contains("A-1"), "{}", plan.sql);
}

/// A read by another unique key that does not select the primary key joins
/// the recorded row with the same unique key. With no such row, the read
/// cannot be seeded, and its replay says what to change.
#[test]
fn a_row_read_by_a_unique_key_takes_the_primary_key_of_a_recorded_row() {
    let schema = schema();
    let by_id = query(
        "SELECT id, email FROM users WHERE id = $1",
        json!([7]),
        json!({"rows": [[7, "a@example.test"]],
               "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
    );
    let name = |email: &str, name: &str| {
        query(
            "SELECT name FROM users WHERE email = $1",
            json!([email]),
            json!({"rows": [{"name": name}], "origins": [origin("name", Some("users"))]}),
        )
    };
    let calls = vec![
        name("a@example.test", "Ann"),
        by_id,
        name("b@example.test", "Bob"),
    ];
    let plan = Recorded::of(&capture(calls)).plan(&schema);
    assert!(
        plan.sql
            .contains(r#"{"email":"a@example.test","id":7,"name":"Ann"}"#),
        "{}",
        plan.sql
    );
    assert!(!plan.sql.contains("Bob"), "{}", plan.sql);
    let ann = as_live(name("a@example.test", "Ann"));
    assert_eq!(plan.incomplete(&schema, &[ann]), None);
    let bob = as_live(name("b@example.test", "Bob"));
    let bob = plan.incomplete(&schema, &[bob]).unwrap();
    assert!(bob.unrecorded.is_none(), "a recorded read takes no answer");
    assert!(
        bob.reason
            .contains("hold no primary key of users (id). Select id"),
        "{}",
        bob.reason
    );
}

/// A recorded read that filters by a column that is not a unique key can
/// miss rows. It takes no answer, so the message names what to change.
#[test]
fn a_recorded_read_by_a_column_that_is_not_a_key_says_what_to_change() {
    let schema = schema();
    let by_name = || {
        query(
            "SELECT id, stock FROM items WHERE name = $1",
            json!(["widget"]),
            json!({"rows": [[1, 4]],
                   "origins": [origin("id", Some("items")), origin("stock", Some("items"))]}),
        )
    };
    let plan = Recorded::of(&capture(vec![by_name()])).plan(&schema);
    let stop = plan.incomplete(&schema, &[as_live(by_name())]).unwrap();
    assert!(stop.unrecorded.is_none());
    assert!(
        stop.reason
            .contains("no parameter is a unique key of items")
            && stop.reason.contains("record the failure again"),
        "{}",
        stop.reason
    );
}
