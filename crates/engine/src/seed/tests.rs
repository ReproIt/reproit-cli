use reproit_record::{Effect, OperationId, Span};

use super::*;
use crate::serve::SeededCall;
use crate::test_support::{capture_with, http_input};
use reproit_record::limits::SEEDED_ROWS;

#[allow(clippy::needless_pass_by_value)]
fn query(sql: &str, params: Value, result: Value) -> (Call, Value) {
    let params = params.as_array().cloned().unwrap_or_default();
    (
        Call::Database {
            system: System::Postgres,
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
        .map(|(seq, (call, result))| {
            Effect::unkeyed(u32::try_from(seq).unwrap(), call, result, None)
        })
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
    let plan = Recorded::of(&capture(vec![inserted.clone(), read.clone()])).plan(&schema());
    assert!(!plan.sql.contains(r#""id":474"#), "{}", plan.sql);
    // The replayed insert gets the recorded ID, or the ID after a seeded
    // row that holds it (decision 304).
    let next = "(SELECT coalesce(max(\"id\") + 1, 1) FROM \"items\")";
    assert!(
        plan.sql.contains(&format!(
            "SELECT setval('public.items_id_seq', greatest(474, {next}), false);"
        )),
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
    let inserted = Recorded::of(&capture(vec![inserted, read.clone()]));
    let plan = inserted.plan(&unique_name);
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

/// A Python hash whose fields are not sorted keeps their order in `$keys`
/// (the redis-py adapter). The seed writes the fields, never `$keys`.
#[test]
fn a_hash_read_writes_its_fields_without_their_order() {
    let reply = json!({"b": "2", "a": "1", "$keys": ["b", "a"]});
    let recorded = Recorded::of(&capture(vec![cache("HGETALL", &["h"], reply)]));
    let plan = recorded.plan(&Schema::default());
    assert_eq!(plan.redis, "\"HSET\" \"h\" \"a\" \"1\" \"b\" \"2\"\n");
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
    let Some(Unread::Rows(table)) = unrecorded.unread else {
        panic!("no table: {:?}", unrecorded.unread);
    };
    assert_eq!(table.name, "items");
    let rows = json!({"ok": {"rows": [{"id": 3, "name": "bolt", "stock": 7}]}});
    let stored = answer_rows(&table, &new_read.call, &rows).unwrap();
    assert_eq!(stored["ok"]["origins"][0]["table"], "items");
    let mut effect = Effect::new(1, new_read.call.clone(), stored);
    effect = effect.into_answer();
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
    let read = |sql: &str, param: Value| query(sql, json!([param]), json!({})).0;
    let answer = |table: &str, call: &Call, rows: Value| {
        let table = &schema.tables[table];
        answer_rows(table, call, &json!({"ok": {"rows": rows}})).unwrap_err()
    };
    let by_id = read("SELECT stock FROM items WHERE id = $1", json!(3));
    let unknown = answer("items", &by_id, json!([{"id": 3, "colour": "red"}]));
    assert!(unknown.contains("items has no column colour"), "{unknown}");
    let keyless = answer("items", &by_id, json!([{"name": "bolt"}]));
    assert!(keyless.contains("primary key column id"), "{keyless}");
    let twice = answer("items", &by_id, json!([{"id": 3}, {"id": 3}]));
    assert!(twice.contains("an earlier row"), "{twice}");
    let write = read("UPDATE items SET stock = 0 WHERE id = $1", json!(3));
    let write = answer("items", &write, json!([{"id": 3}]));
    assert!(write.contains("a write takes no answer"), "{write}");
    // A row with the key of a recorded row is not seeded: the recorded row
    // stays, and the live result shows that the answer does not match it
    // (decision 293).
    let mut edited = capture(vec![items_read()]);
    let by_name = read("SELECT id, name FROM items WHERE name = $1", json!("x"));
    let rows = json!({"ok": {"rows": [{"id": 1, "name": "x"}],
        "origins": [origin("id", Some("items")), origin("name", Some("items"))]}});
    let effect = Effect::new(1, by_name.clone(), rows).into_answer();
    edited.target.effects.push(effect);
    let plan = Recorded::of(&edited).plan(&schema);
    assert_eq!(plan.incomplete, None);
    assert!(!plan.sql.contains(r#""name":"x""#), "{}", plan.sql);
    let origins = json!([origin("id", Some("items")), origin("name", Some("items"))]);
    let found = |name: &str| {
        let rows = json!({"rows": [{"id": 1, "name": name}], "origins": origins});
        live(
            "SELECT id, name FROM items WHERE name = $1",
            json!(["x"]),
            rows,
        )
    };
    let lacks = plan.incomplete(&schema, &[found("widget")]).unwrap().reason;
    assert!(lacks.contains("lacks a row of its answer"), "{lacks}");
    assert_eq!(plan.incomplete(&schema, &[found("x")]), None);
}

/// Decision 293: a filter that binds a unique key of the seeded schema
/// reads at most one row. It is complete when the capture read or made that
/// row. Any other read stops with the rows that it found in the seeded
/// database, as an answer file holds them. A parameter that only equals a
/// key value of a seeded row is no key.
#[test]
fn a_read_by_a_unique_key_reads_one_row_and_other_reads_stop_with_their_rows() {
    let schema = schema();
    let made = query(
        "INSERT INTO users (email, name) VALUES ($1, $2) RETURNING id",
        json!(["ann-mask", "Ann"]),
        json!({"rows": [{"id": 7}], "origins": [origin("id", Some("users"))]}),
    );
    let plan = Recorded::of(&capture(vec![items_read(), made])).plan(&schema);
    let origins = json!([origin("id", Some("users")), origin("name", Some("users"))]);
    let row = json!({"rows": [{"id": 7, "name": "Ann"}], "origins": origins});
    let by_email = live(
        "SELECT id, name FROM users WHERE email = $1",
        json!(["ann-mask"]),
        row.clone(),
    );
    assert_eq!(
        plan.incomplete(&schema, std::slice::from_ref(&by_email)),
        None
    );
    let update = live(
        "UPDATE users SET name = $1 WHERE id = $2",
        json!(["B", 7]),
        json!({}),
    );
    assert_eq!(plan.incomplete(&schema, &[update]), None);
    let other = live(
        "SELECT id, name FROM users WHERE email = $1",
        json!(["bob-mask"]),
        json!({}),
    );
    assert!(plan.incomplete(&schema, &[other]).is_some());
    // `name` is no unique key, so the read can find rows of users that the
    // capture never saw. It stops with the row that it found.
    let by_name = live(
        "SELECT id, name FROM users WHERE name = $1",
        json!(["Ann"]),
        row,
    );
    let stop = plan
        .incomplete(&schema, &[by_name])
        .unwrap()
        .unrecorded
        .unwrap();
    let found = json!({"ok": {"rows": [{"id": 7, "name": "Ann"}]}});
    assert_eq!(stop.found, Some(found));
    // The old rule took any parameter equal to a key of a seeded row: stock 1
    // is not item 1.
    let stock = json!({"rows": [], "origins": [origin("id", Some("items"))]});
    let by_stock = live("SELECT id FROM items WHERE stock = $1", json!([1]), stock);
    let stop = plan
        .incomplete(&schema, &[by_stock])
        .unwrap()
        .unrecorded
        .unwrap();
    // It found no row, so its file says that no row matches (decision 304).
    let none = json!({"ok": {"rows": [], "example": {"id": null, "stock": 1}}});
    assert_eq!(stop.found, Some(none));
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

// Decision 186 (trial 13): reads that can reach no unread row, although no
// seeded row has their key.

/// A capture that read user 7, so `users` is known only in part.
fn user_seven() -> Recorded {
    let user = query(
        "SELECT id, email FROM users WHERE id = $1",
        json!([7]),
        json!({"rows": [[7, "a@example.test"]],
               "origins": [origin("id", Some("users")), origin("email", Some("users"))]}),
    );
    Recorded::of(&capture(vec![user]))
}

fn no_user() -> Value {
    json!({"rows": [], "origins": [origin("name", Some("users"))]})
}

fn stops(plan: &Plan, schema: &Schema, call: SeededCall) -> bool {
    plan.incomplete(schema, &[call]).is_some()
}

fn at(operation: &str, call: SeededCall) -> SeededCall {
    let operation_id = OperationId::try_from(operation.to_owned()).unwrap();
    SeededCall {
        operation_id,
        ..call
    }
}

/// Trial 13: `/users/does-not-matter` parsed the id to null. `id = NULL` is
/// never true, so the read matches no row. A null that does not sit in a
/// term that every row must meet proves nothing.
#[test]
fn a_key_term_with_a_null_parameter_reads_no_row() {
    let schema = schema();
    let plan = user_seven().plan(&schema);
    let read = |sql: &str, params: Value| live(sql, params, no_user());
    let by_id = "SELECT id, name FROM users WHERE id = $1";
    assert!(!stops(&plan, &schema, read(by_id, json!([null]))));
    let both = "SELECT name FROM users u WHERE (u.id = $1 AND name IS NOT NULL)";
    assert!(!stops(&plan, &schema, read(both, json!([null]))));
    assert!(stops(&plan, &schema, read(by_id, json!([8]))));
    for sql in [
        "SELECT name FROM users WHERE (id = $1) IS NULL",
        "SELECT name FROM users WHERE id = $1 OR email = $2",
        "SELECT name FROM users WHERE id IS NOT DISTINCT FROM $1",
    ] {
        let params = json!([null, "b@example.test"]);
        assert!(stops(&plan, &schema, read(sql, params)), "{sql}");
    }
}

/// `users` and `tokens`, whose key is a UUID.
fn with_tokens() -> Schema {
    let column = |name: &str, kind: &str| {
        json!({"name": name, "type": kind, "not_null": true, "has_default": false,
               "generated": false, "enum_first": null})
    };
    let tokens = json!({"name": "tokens", "columns": [column("id", "uuid"),
        column("owner", "text")], "primary_key": ["id"], "unique_keys": [["id"]],
        "sequences": null});
    let mut tables: Vec<Value> = schema().tables.values().map(table_json).collect();
    tables.push(tokens);
    Schema::parse(&Value::Array(tables).to_string()).unwrap()
}

fn table_json(table: &Table) -> Value {
    let columns = table.columns.iter().map(|c| {
        json!({"name": c.name, "type": c.type_name, "not_null": c.not_null,
               "has_default": c.has_default, "generated": c.generated, "enum_first": null})
    });
    json!({"name": table.name, "columns": columns.collect::<Vec<_>>(),
           "primary_key": table.primary_key, "unique_keys": table.unique_keys, "sequences": null})
}

/// A parameter that the column type refuses stops the statement when it is
/// bound, before it reads a row. Only text with no digit for an integer, and
/// text that is not a UUID for a UUID, count.
#[test]
fn a_parameter_that_the_key_type_refuses_reads_no_row() {
    let schema = with_tokens();
    let token = query(
        "SELECT owner FROM tokens WHERE id = $1",
        json!(["6f1c1a2e-0000-4000-8000-000000000001"]),
        json!({"rows": [["ann"]], "origins": [origin("owner", Some("tokens"))]}),
    );
    let mut recorded = user_seven();
    recorded
        .rows
        .extend(Recorded::of(&capture(vec![token])).rows);
    let plan = recorded.plan(&schema);
    let user = |param: Value| {
        live(
            "SELECT name FROM users WHERE id = $1",
            json!([param]),
            no_user(),
        )
    };
    let owner = |param: Value| {
        let none = json!({"rows": [], "origins": [origin("owner", Some("tokens"))]});
        live(
            "SELECT owner FROM tokens WHERE id = $1",
            json!([param]),
            none,
        )
    };
    let refused = [
        user(json!("does-not-matter")),
        user(json!(true)),
        owner(json!("abc")),
        owner(json!(42)),
    ];
    for call in refused {
        assert!(!stops(&plan, &schema, call));
    }
    let mask = format!("redacted-{}", "0a".repeat(16));
    let email = live(
        "SELECT id FROM users WHERE email = $1",
        json!(["nope"]),
        no_user(),
    );
    for (name, call) in [
        ("digits", user(json!("12abc"))),
        ("a number", user(json!(8))),
        ("a mask", user(json!(mask))),
        (
            "a UUID",
            owner(json!("{6F1C1A2E-0000-4000-8000-000000000002}")),
        ),
        ("text", email),
    ] {
        assert!(stops(&plan, &schema, call), "{name}");
    }
}

/// A capture whose target read a user with `sql` and found no row at 10
/// us. With `write_us`, a prefix operation that started then deletes rows.
fn empty_read(sql: &str, write_us: Option<u64>) -> Recorded {
    empty_read_after(sql, write_us, "DELETE FROM orgs WHERE id = $1")
}

/// `empty_read` with the write `write_sql`.
fn empty_read_after(sql: &str, write_us: Option<u64>, write_sql: &str) -> Recorded {
    let mut capture = capture(vec![query(sql, json!([9]), no_user())]);
    capture.target.span = Some(Span {
        start_us: 5,
        end_us: 20,
    });
    capture.target.effects[0].at_us = Some(10);
    if let Some(start_us) = write_us {
        let delete = query(write_sql, json!([3]), json!({"rows": []}));
        let mut write = capture.target.clone();
        write.id = OperationId::try_from("h0".to_owned()).unwrap();
        write.span = Some(Span {
            start_us,
            end_us: start_us + 30,
        });
        write.effects = vec![Effect::new(0, delete.0, delete.1)];
        capture.prefix.push(write);
    }
    let mut recorded = Recorded::of(&capture);
    recorded.rows.extend(user_seven().rows);
    recorded
}

/// A read by a full key that found no row, before any write that could
/// remove one, shows that no row has that key. A new read by that key
/// then reads no unread row.
#[test]
fn an_empty_read_by_a_key_shows_that_no_row_has_it() {
    let schema = schema();
    let by_id = "SELECT id, name FROM users WHERE id = $1";
    let new_read = |id: i64| {
        live(
            "SELECT email FROM users WHERE id = $1",
            json!([id]),
            no_user(),
        )
    };
    let plan = empty_read(by_id, None).plan(&schema);
    assert!(!stops(&plan, &schema, new_read(9)));
    assert!(stops(&plan, &schema, new_read(10)));
    // A write that can have run first (a cascade or a trigger can delete a
    // user) leaves the absence unknown. A write after the read does not.
    let plan = empty_read(by_id, Some(8)).plan(&schema);
    assert!(stops(&plan, &schema, new_read(9)));
    let plan = empty_read(by_id, Some(11)).plan(&schema);
    assert!(!stops(&plan, &schema, new_read(9)));
    // A plain insert removes no row, so an empty read after it still shows
    // the seeded state (decision 304). An upsert can change a row.
    let insert = "INSERT INTO orgs (id) VALUES ($1)";
    let plan = empty_read_after(by_id, Some(8), insert).plan(&schema);
    assert!(!stops(&plan, &schema, new_read(9)));
    let upsert = "INSERT INTO orgs (id) VALUES ($1) ON CONFLICT (id) DO UPDATE SET id = 1";
    let plan = empty_read_after(by_id, Some(8), upsert).plan(&schema);
    assert!(stops(&plan, &schema, new_read(9)));
    // Another condition, a limit, or an offset can hide a row with the key.
    for sql in [
        "SELECT id, name FROM users WHERE id = $1 AND name = 'x'",
        "SELECT id, name FROM users WHERE id = $1 LIMIT 0",
        "SELECT id, name FROM users WHERE id = $1 OFFSET 2",
    ] {
        let plan = empty_read(sql, None).plan(&schema);
        assert!(stops(&plan, &schema, new_read(9)), "{sql}");
    }
}

/// A recorded read that replay makes again at its place, with its recorded
/// result, showed the app what production showed it. Trial 13: a prefix
/// request read `users` with a key that no seeded row has.
#[test]
fn a_recorded_read_with_its_recorded_result_needs_no_seeded_key() {
    let schema = schema();
    let by_name = |rows: Value| {
        let origins = json!([origin("id", Some("items")), origin("stock", Some("items"))]);
        as_live(query(
            "SELECT id, stock FROM items WHERE name = $1",
            json!(["widget"]),
            json!({"rows": rows, "origins": origins}),
        ))
    };
    let recorded = by_name(json!([[1, 4]]));
    let capture = capture(vec![(recorded.call, recorded.result)]);
    let plan = Recorded::of(&capture).plan(&schema);
    let same = || at("h1", by_name(json!([[1, 4]])));
    assert_eq!(plan.incomplete(&schema, &[same()]), None);
    // Another result, another operation, or a second call has no recorded
    // result to match.
    assert!(stops(
        &plan,
        &schema,
        at("h1", by_name(json!([[1, 4], [2, 9]])))
    ));
    assert!(stops(
        &plan,
        &schema,
        at("startup", by_name(json!([[1, 4]])))
    ));
    assert!(plan.incomplete(&schema, &[same(), same()]).is_some());
}

/// A long prefix holds unrelated requests, so the reason names the one
/// whose call stopped replay.
#[test]
fn an_incomplete_read_names_its_operation() {
    let schema = schema();
    let mut capture = capture(vec![]);
    let mut earlier = capture.target.clone();
    earlier.id = OperationId::try_from("h0".to_owned()).unwrap();
    earlier.name = "GET /users/:id".into();
    capture.prefix.push(earlier);
    capture.target.name = "POST /orders".into();
    let mut recorded = Recorded::of(&capture);
    recorded.rows.extend(user_seven().rows);
    let plan = recorded.plan(&schema);
    let read = || {
        live(
            "SELECT name FROM users WHERE id = $1",
            json!([8]),
            no_user(),
        )
    };
    let reason = plan.incomplete(&schema, &[at("h0", read())]).unwrap();
    let place = "in the prefix operation h0 (GET /users/:id), before the target:";
    assert!(reason.reason.contains(place), "{}", reason.reason);
    let reason = plan.incomplete(&schema, &[at("h1", read())]).unwrap();
    let place = "in the target h1 (POST /orders):";
    assert!(reason.reason.contains(place), "{}", reason.reason);
}

/// Each seed part takes only the calls of its own system: rows that a SQLite
/// read returned never become Postgres rows.
#[test]
fn a_system_with_no_seed_part_seeds_nothing() {
    let (mut read, result) = items_read();
    if let Call::Database { system, .. } = &mut read {
        *system = System::Sqlite;
    }
    let plan = Recorded::of(&capture(vec![(read, result)])).plan(&schema());
    assert!(!plan.sql.contains("INSERT"), "{}", plan.sql);
    assert_eq!(plan.incomplete, None);
}

/// Decision 296: a mask is longer than its value, so the seed lifts the length
/// limit of each `VARCHAR(n)` and `CHAR(n)` column that the schema names,
/// before it writes the rows.
#[test]
fn the_seed_widens_length_limited_columns_first() {
    let column = |name: &str, widen: Option<&str>| {
        json!({"name": name, "type": "character varying(20)", "not_null": false,
               "has_default": false, "generated": false, "enum_first": null, "widen": widen})
    };
    let schema = Schema::parse(
        &json!([{"name": "app.people", "columns": [
            column("id", None), column("name", Some(r#"ALTER COLUMN "name" TYPE varchar"#))],
            "primary_key": ["id"], "unique_keys": null, "sequences": null}])
        .to_string(),
    )
    .unwrap();
    let plan = Recorded::of(&capture(vec![])).plan(&schema);
    let widen = "ALTER TABLE \"app\".\"people\" ALTER COLUMN \"name\" TYPE varchar;\n";
    assert!(
        plan.sql.starts_with(&format!(
            "BEGIN;\nSET LOCAL session_replication_role = replica;\n{widen}"
        )),
        "{}",
        plan.sql
    );
}

/// Decision 297: the seeded database makes a MySQL `ENUM` or `SET` a
/// `VARCHAR` and a Postgres enum `text`, so a read of it has the recorded
/// fields. Another type still differs.
#[test]
fn a_seeded_enum_column_reads_as_the_recorded_one() {
    let fields = |fields: Value| super::reach::widthless(json!({"ok": {"fields": fields}}));
    let mysql = |kind: u64, flags: u64| json!([{"type": kind, "columnType": kind, "flags": flags}]);
    assert_eq!(fields(mysql(254, 256 | 1)), fields(mysql(253, 1)));
    assert_eq!(fields(mysql(254, 2048)), fields(mysql(253, 0)));
    assert_ne!(fields(mysql(254, 0)), fields(mysql(253, 0)));
    let postgres = |oid: u64| json!([{"name": "size", "dataTypeID": oid}]);
    assert_eq!(fields(postgres(16_390)), fields(postgres(25)));
    assert_ne!(fields(postgres(1043)), fields(postgres(25)));
}

/// Decision 296: a write that failed in the capture because a value was too
/// long for its column would succeed in the widened seeded database, so a
/// live call at its place makes the replay incomplete, never `fixed`.
#[test]
fn a_recorded_write_that_was_too_long_is_not_replayed_live() {
    let (call, _) = query(
        "INSERT INTO users (name) VALUES ($1)",
        json!(["x"]),
        Value::Null,
    );
    let error = json!({"error": {"code": "22001", "message": "value too long"}});
    let plan = Recorded::of(&capture(vec![(call.clone(), error)])).plan(&schema());
    let live = |operation: &str| SeededCall {
        operation_id: OperationId::try_from(operation.to_owned()).unwrap(),
        seq: 0,
        call: call.clone(),
        result: json!({"ok": {"rows": [], "rowCount": 1}}),
    };
    let stop = plan.incomplete(&schema(), &[live("h1")]).unwrap();
    assert!(
        stop.reason.contains("too long for its column"),
        "{}",
        stop.reason
    );
    assert_eq!(plan.incomplete(&schema(), &[live("h2")]), None);
}
