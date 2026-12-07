//! Decision 234: a bare `name` is masked next to another person field or in
//! a table of people, and stays raw elsewhere.

use std::borrow::Cow;

use super::*;

fn keyed() -> Redactor {
    Redactor::with_key(Redact::default(), checked_key(&[9; 32]).ok())
}

/// The request body of trial 19, where the bare `name` stayed clear.
fn signup() -> Value {
    json!({"email": "jane@example.com", "password": "pw-123456", "token": "tok-123456",
        "name": "Jane  Doe"})
}

fn mysql(sql: &str, params: Vec<Value>) -> Call {
    Call::Database {
        system: System::Mysql,
        sql: sql.into(),
        params,
    }
}

fn rows(rows: &Value) -> Value {
    json!({"ok": {"rows": rows, "fields": [{"name": "name"}]}})
}

fn body(capture: &Capture) -> &Value {
    match &capture.target.input {
        Input::Http {
            body: Body::Json { value },
            ..
        } => value,
        _ => panic!("json body expected"),
    }
}

/// Regression (trial 19): the bare `name` of a signup body, its MySQL
/// `INSERT`, and its rows are masked with no rule, as a subject.
#[test]
fn trial_19_bare_name_is_masked_with_the_default_rules() {
    let redactor = keyed();
    let insert = "INSERT INTO users (email, password, name) VALUES (?, ?, ?)";
    let params = ["jane@example.com", "pw-123456", "Jane  Doe"].map(|p| json!(p));
    let effects = vec![
        effect(
            0,
            mysql(insert, params.to_vec()),
            json!({"ok": {"rows": []}}),
        ),
        effect(
            1,
            mysql("SELECT id, name FROM `Users` WHERE id = ?", vec![json!(1)]),
            rows(&json!([{"id": 1, "name": "Ann Lee"}])),
        ),
        effect(
            2,
            mysql(
                "INSERT INTO app.customer SET ?",
                vec![json!({"name": "Bo Ek"})],
            ),
            json!({"ok": {"rows": []}}),
        ),
    ];
    let input = http_input("POST", "/signup", signup());
    let redacted = redactor.redact(capture_with(input, effects, json!({"hello": "Jane  Doe"})));
    let name = redactor.mask("jane doe");
    assert_eq!(body(&redacted)["name"], json!(name));
    let Call::Database { params, .. } = &redacted.target.effects[0].call else {
        panic!("database call expected");
    };
    assert_eq!(params[2], json!(name));
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    for raw in ["Jane", "Ann Lee", "Bo Ek"] {
        assert!(!text.contains(raw), "{raw} in {text}");
    }
    for subject in ["jane doe", "ann lee", "bo ek"] {
        let hex = mask_hex(&redactor.mask(subject)).unwrap().to_owned();
        assert!(redacted.subjects.contains(&hex), "{subject}");
    }
}

/// A product's name stays raw: in a body, an SQL parameter, a row of a
/// `products` table, and JSON text. The same JSON text with an email is
/// masked.
#[test]
fn a_product_name_stays_raw() {
    let redactor = keyed();
    let insert = "INSERT INTO products (name, sku) VALUES (?, ?)";
    let select = "SELECT name, sku FROM products WHERE sku = ?";
    let cached =
        json!({"ok": {"value": "[{\"name\":\"Gizmo\"},{\"name\":\"Kit Lu\",\"phone\":null}]"}});
    let get = Call::Cache {
        command: "GET".into(),
        args: vec![json!("items")],
    };
    let effects = vec![
        effect(
            0,
            mysql(insert, vec![json!("Widget"), json!("W-1")]),
            json!({"ok": {"rows": []}}),
        ),
        effect(
            1,
            mysql(select, vec![json!("W-1")]),
            rows(&json!([{"name": "Widget"}])),
        ),
        effect(2, get, cached),
    ];
    let input = http_input("POST", "/products", json!({"name": "Widget", "sku": "W-1"}));
    let redacted = redactor.redact(capture_with(input, effects, Value::Null));
    assert_eq!(body(&redacted)["name"], json!("Widget"));
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    assert_eq!(text.matches("Widget").count(), 3, "{text}");
    assert!(text.contains("Gizmo") && !text.contains("Kit Lu"), "{text}");
    assert!(redacted.subjects.len() == 1, "{:?}", redacted.subjects);
}

/// A check over a masked name gives `same`: the replayed app echoes the
/// masked request, and a live run gives the raw name back.
#[test]
fn a_check_over_a_masked_name_is_the_same() {
    let redactor = keyed();
    let input = http_input("POST", "/signup", signup());
    let response = json!({"user": {"name": "Jane  Doe", "email": "jane@example.com"}});
    let mut redacted = redactor.redact(capture_with(input, vec![], response));
    redacted.mask_key = None;
    let masked = body(&redacted).clone();
    let echo = json!({"user": {"name": masked["name"], "email": masked["email"]}});
    let actual = Outcome::new(200, vec![], Body::Json { value: echo }, None);
    let end = crate::compare::ReplayEnd::Outcome {
        outcome: actual,
        handled: true,
        peak_memory_bytes: None,
    };
    let verdict = crate::compare::compare(&redacted, &end, &[]).verdict;
    assert_eq!(verdict, reproit_record::Verdict::Same);
    let live = json!({"user": {"name": "Jane Doe", "email": "jane@example.com"}});
    let live = Outcome::new(200, vec![], Body::Json { value: live }, None);
    let found = crate::compare::compared(&redacted.expected, &live, &[], Some(&redactor)).err();
    assert_eq!(found, None);
}

/// The journal masks a bare name in the same places and names its subject.
/// A product row, and a name with no person next to it, take the fast path.
#[test]
fn bare_names_in_the_journal() {
    use base64::Engine as _;
    let redactor = keyed();
    let raw = base64::engine::general_purpose::STANDARD.encode(signup().to_string());
    let rust = serde_json::to_value(http_input("POST", "/signup", signup())).unwrap();
    let node = json!({"kind": "http", "input": {"method": "POST", "path": "/signup",
        "headers": [], "body": {"raw": raw, "content_type": "application/json"}}});
    let begin = |input: Value| {
        json!({"t": "begin", "id": "h1", "name": "POST /signup", "parent": null,
            "input": input})
    };
    let insert = mysql(
        "INSERT INTO members (name) VALUES (?)",
        vec![json!("Jo Kim")],
    );
    let row = mysql("SELECT name FROM Persons", vec![]);
    for (record, raw) in [
        (begin(rust), "Jane"),
        (begin(node), "Jane"),
        (
            json!({"t": "effect", "id": "h1", "call": insert, "result": {"ok": {"rows": []}}}),
            "Jo Kim",
        ),
        (
            json!({"t": "effect", "id": "h1", "call": row,
                "result": rows(&json!([{"name": "Al Ng"}]))}),
            "Al Ng",
        ),
    ] {
        let record = record.to_string();
        let out = redactor.journal(record.as_bytes(), false).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains(raw), "{raw} in {text}");
        assert!(!redactor.journal_subjects(&out).is_empty(), "{text}");
    }
    let bench = Call::Database {
        system: System::Postgres,
        sql: "SELECT id, name, price FROM bench_items WHERE id = $1".into(),
        params: vec![json!(1)],
    };
    let product = rows(&json!([{"id": 1, "name": "lamp", "price": "49.90"}]));
    let plain = mysql(
        "UPDATE tags SET name = ? WHERE id = ?",
        vec![json!("red"), json!(2)],
    );
    let node = base64::engine::general_purpose::STANDARD.encode(r#"{"name":"lamp","qty":2}"#);
    let node = json!({"kind": "http", "input": {"method": "POST", "path": "/items",
        "headers": [], "body": {"raw": node, "content_type": "application/json"}}});
    for record in [
        json!({"t": "effect", "id": "h1", "call": bench, "result": product}),
        json!({"t": "effect", "id": "h1", "call": plain, "result": {"ok": {"rows": []}}}),
        begin(node),
    ] {
        let record = record.to_string();
        let out = redactor.journal(record.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)), "parsed {record}");
    }
}

/// Regression (decision 243): the word search of decision 234 found `user`
/// in the `user_id` column of each `todo-axum` query, so every database
/// record with a `fields` schema was parsed. Only a table of people, as the
/// parse reads it, makes the scan parse a record.
#[test]
fn a_user_id_column_keeps_the_journal_fast_path() {
    let redactor = keyed();
    let postgres = |sql: &str| Call::Database {
        system: System::Postgres,
        sql: sql.into(),
        params: vec![json!(7)],
    };
    let todos = postgres("SELECT id, title, done FROM todos WHERE user_id = $1");
    let result = json!({"ok": {"rows": [{"id": 1, "title": "milk", "done": false}],
        "fields": [{"name": "id", "dataTypeID": 20}, {"name": "title", "dataTypeID": 25}]}});
    let record = json!({"t": "effect", "id": "h1", "call": todos, "result": result}).to_string();
    let out = redactor.journal(record.as_bytes(), false).unwrap();
    assert!(matches!(out, Cow::Borrowed(_)), "parsed {record}");
    // Quoted names are escaped in the record, and SQL that the reader cannot
    // read counts when it holds a table word.
    for sql in [
        r#"SELECT "name" FROM "users" WHERE id = $1"#,
        "SELECT name FROM t -- users",
    ] {
        let record = json!({"t": "effect", "id": "h1", "call": postgres(sql),
            "result": rows(&json!([{"name": "Al Ng"}]))})
        .to_string();
        let out = redactor.journal(record.as_bytes(), false).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("Al Ng"), "{sql}: {text}");
    }
}
