//! Decision 244: every string is masked by default unless it is clearly not
//! personal data, and `[redact] keep` leaves more raw without weakening a rule.

use reproit_record::config::{Config, JsonPath};
use reproit_record::{ErrorIdentity, Operation, OperationId, Outcome, Verdict};

use super::*;

const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

fn keyed(keep: &[&str]) -> Redactor {
    let keep = keep
        .iter()
        .map(|path| JsonPath::try_from((*path).to_owned()).unwrap());
    let rules = Redact {
        keep: keep.collect(),
        keep_bodies: vec!["POST /files".into()],
        ..Redact::default()
    };
    Redactor::with_key(rules, checked_key(&[9; 32]).ok())
}

fn json_body(capture: &Capture) -> &Value {
    match &capture.target.input {
        Input::Http {
            body: Body::Json { value },
            ..
        } => value,
        other => panic!("json body expected: {other:?}"),
    }
}

#[test]
fn each_raw_class_holds_at_and_beyond_its_bound() {
    let token = "a".repeat(32);
    let raw = [
        "",
        token.as_str(),
        "Ab_9.-x",
        "   ",
        "\t\n",
        "49.90",
        "-123456789012345678901234567890123.45",
        "+1234567890123456789012345678901234",
        "838:59:58",
        "-838:59:58.000001",
        "-10:30",
        "2026-12-07",
        "10:30",
        "10:30:00",
        "10:30:00.123456789",
        "2026-12-07T10:30:00Z",
        "2026-12-07t10:30:00z",
        "2026-12-07 10:30:00+00",
        "2026-12-07T10:30:00.5+0100",
        "2026-12-07T10:30:00.5-01:00",
        UUID,
        "123E4567-E89B-12D3-A456-426614174000",
        "{123e4567-e89b-12d3-a456-426614174000}",
        "urn:uuid:123e4567-e89b-12d3-a456-426614174000",
        "redacted-0123456789abcdef0123456789abcdef",
    ];
    for text in raw {
        assert!(stays_raw(text), "{text:?} should stay raw");
    }
    let long = "a".repeat(33);
    let masked = [
        long.as_str(),
        "a@b",
        "ann@corp.io",
        "buy milk",
        " a ",
        "a/b",
        "a:b",
        "café",
        "2026-12-7 10:30",
        "10:30:00.1234567890",
        "10:3",
        "8388:59:58",
        "--10:30",
        "1234567890.1234567890.1234567890.123",
        "123456789012345678901234567890123.",
        "2026-12-07T10:30:00+1",
        "2026-12-07T10:30:00+01:0",
        "123e4567-e89b-12d3-a456-42661417400",
        "123e4567-e89b-12d3-a456-42661417400g",
        "123e4567e89b-12d3-a456-4266141740000",
        "{123e4567-e89b-12d3-a456-426614174000",
    ];
    for text in masked {
        assert!(!stays_raw(text), "{text:?} should be masked");
    }
}

/// One capture with each scope of decision 244: the inbound request and
/// response, an outbound HTTP call, SQL parameters and rows, a MySQL
/// `SET ?` object, a MongoDB command and result, a cache value, and a job.
fn every_scope() -> Capture {
    let mut input = http_input(
        "POST",
        "/users/Jane%20Doe/notes?q=hello%20world&page=2#top",
        json!({"title": "buy milk", "status": "open", "at": "2026-12-07T10:00:00Z", "id": UUID,
            "n": 3, "ok": true, "none": null, "json": "{\"note\":\"call Ann\",\"k\":\"v\"}"}),
    );
    if let Input::Http { headers, .. } = &mut input {
        headers.extend([
            ("accept-language".into(), "en-US,en;q=0.9".into()),
            ("x-note".into(), "Jane's note".into()),
            ("authorization".into(), "Bearer tok-1234567890".into()),
        ]);
    }
    let http = Call::Http {
        method: "POST".into(),
        url: "https://crm.test:8443/v1/people/Jane%20Doe?tag=vip&q=a%20b".into(),
        headers: vec![("x-amz-date".into(), "20261207T100000Z".into())],
        body: Body::Text {
            text: "hello there".into(),
        },
    };
    let http_result = json!({"ok": {"status": 200, "headers": [["x-msg", "all good"], ["x-amz-checksum-crc32", "cQ0SKA=="],
        ["content-type", "text/plain"], ["location", "/v1/people/Jane%20Doe?q=a%20b"]],
        "body": {"encoding": "text", "text": "fine thanks"}}});
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO todos (title, state) VALUES ($1, $2)".into(),
        params: vec![json!("buy milk"), json!("open")],
    };
    let rows = json!({"ok": {"rows": [{"title": "buy milk", "state": "open", "n": 1,
        "raw": "\\x00ff", "tags": ["a b", "\\x01"], "odd": "\\x0", "data": {"$bytes": "Ynl0ZXM="}}],
        "fields": [{"name": "title"}], "origins": [{"table": "todos", "column": "title",
        "name": "title"}], "command": "SELECT"}});
    let set = Call::Database {
        system: System::Mysql,
        sql: "INSERT INTO todos SET ?".into(),
        params: vec![json!({"title": "buy milk", "state": "open"})],
    };
    let find = Call::Database {
        system: System::Mongodb,
        sql: r#"{"collection":"notes","db":"app","op":"find"}"#.into(),
        params: vec![json!({"find": "notes", "filter": {"text": "call Ann",
            "re": {"$regularExpression": {"pattern": "^Ann Lee", "options": "i"}}},
            "lsid": {"id": {"$binary": {"base64": "EjRWeJCrze8SNFZ4kKvN7w==", "subType": "04"}}},
            "$keys": ["find", "filter", "lsid"]})],
    };
    let found = json!({"ok": {"cursor": {"firstBatch": [{"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"},
        "text": "call Ann", "re": {"$regularExpression": {"pattern": "^Ann Lee", "options": "i"}},
        "blob": {"$binary": {"base64": "aGVsbG8gd29ybGQ=", "subType": "00"}}}]}}});
    let cache_set = Call::Cache {
        command: "SET".into(),
        args: vec![
            json!("note:Jane Doe"),
            json!("call Ann"),
            json!("EX"),
            json!("60"),
        ],
    };
    let hset = Call::Cache {
        command: "HSET".into(),
        args: vec![json!("h"), json!("first field"), json!("a value")],
    };
    let effects = vec![
        Effect::new(0, http, http_result),
        Effect::new(1, insert, json!({"ok": {"rows": []}})),
        Effect::new(
            2,
            Call::Database {
                system: System::Postgres,
                sql: "SELECT title, state FROM todos".into(),
                params: vec![],
            },
            rows,
        ),
        Effect::new(3, set, json!({"ok": {"affectedRows": 1}})),
        Effect::new(4, find, found),
        Effect::new(5, cache_set, json!({"ok": "OK"})),
        Effect::new(6, hset, json!({"ok": 1})),
        Effect::new(
            7,
            Call::Env {
                name: "REGION".into(),
            },
            json!({"ok": {"value": "eu west"}}),
        ),
    ];
    let response = json!({"message": "saved buy milk", "count": 1});
    let mut capture = capture_with(input, effects, response);
    capture.prefix.push(Operation {
        id: OperationId::startup().child('j', 1),
        effects: vec![],
        input: Input::Job {
            message: json!({"to": "Jane Doe", "kind": "mail"}),
        },
        ..capture.target.clone()
    });
    capture
}

/// The request, the response, the outbound HTTP call, and the job.
#[test]
fn each_message_scope_masks_its_strings_and_keeps_its_structure() {
    let redactor = keyed(&[]);
    let mask = |text: &str| redactor.mask(text);
    let redacted = redactor.redact(every_scope());
    let Input::Http { path, headers, .. } = &redacted.target.input else {
        panic!("http input expected");
    };
    let path_mask = mask("Jane Doe");
    assert_eq!(
        path,
        &format!(
            "/users/{path_mask}/notes?q={}&page=2#top",
            mask("hello world")
        )
    );
    let header = |name: &str| headers.iter().find(|(n, _)| n == name).unwrap().1.clone();
    assert_eq!(header("content-type"), "application/json");
    assert_eq!(header("accept-language"), "en-US,en;q=0.9");
    assert_eq!(header("x-note"), mask("Jane's note"));
    assert_eq!(
        header("authorization"),
        format!("Bearer {}", mask("tok-1234567890"))
    );
    let body = json_body(&redacted);
    let note = format!(r#"{{"note":"{}","k":"v"}}"#, mask("call Ann"));
    let want = json!({"title": mask("buy milk"), "status": "open", "at": "2026-12-07T10:00:00Z",
        "id": UUID, "n": 3, "ok": true, "none": null, "json": note});
    assert_eq!(body, &want);
    let effects = &redacted.target.effects;
    let Call::Http {
        url, headers, body, ..
    } = &effects[0].call
    else {
        panic!("http call expected");
    };
    let people = format!("https://crm.test:8443/v1/people/{path_mask}");
    assert_eq!(url, &format!("{people}?tag=vip&q={}", mask("a b")));
    assert_eq!(headers[0].1, "20261207T100000Z");
    assert_eq!(
        body,
        &Body::Text {
            text: mask("hello there")
        }
    );
    let result = &effects[0].result()["ok"];
    // A redirect URL gets the masks of the call URL, so a client that
    // follows it in replay asks for the URL of the next recorded call.
    let location = format!("/v1/people/{path_mask}?q={}", mask("a b"));
    assert_eq!(
        result["headers"],
        json!([
            ["x-msg", mask("all good")],
            ["content-type", "text/plain"],
            ["location", location]
        ]),
        "a masked checksum of a masked body goes"
    );
    assert_eq!(
        result["body"],
        json!({"encoding": "text", "text": mask("fine thanks")})
    );
    let Body::Json { value } = &redacted.expected.body else {
        panic!("json response expected");
    };
    assert_eq!(
        value,
        &json!({"message": mask("saved buy milk"), "count": 1})
    );
    assert_eq!(
        redacted.expected.body_digest,
        redacted.expected.body.digest()
    );
    let Input::Job { message } = &redacted.prefix[0].input else {
        panic!("job expected");
    };
    assert_eq!(message, &json!({"to": path_mask, "kind": "mail"}));
    // Default masks are no subjects, and a second pass changes nothing.
    assert!(redacted.subjects.is_empty(), "{:?}", redacted.subjects);
    assert_eq!(redactor.redact(redacted.clone()), redacted);
}

/// SQL, MongoDB, cache, and environment values.
#[test]
fn each_storage_scope_masks_its_values_and_keeps_its_schema() {
    let redactor = keyed(&[]);
    let mask = |text: &str| redactor.mask(text);
    let redacted = redactor.redact(every_scope());
    let effects = &redacted.target.effects;
    let Call::Database { params, .. } = &effects[1].call else {
        panic!("database call expected");
    };
    assert_eq!(params, &vec![json!(mask("buy milk")), json!("open")]);
    let ok = &effects[2].result()["ok"];
    assert_eq!(
        ok["rows"][0],
        json!({"title": mask("buy milk"), "state": "open", "n": 1, "raw": "\\x00ff",
            "tags": [mask("a b"), "\\x01"], "odd": mask("\\x0"),
            "data": {"$bytes": "Ynl0ZXM="}}),
        "bytes stay, as a binary body does"
    );
    assert_eq!(ok["origins"][0]["column"], json!("title"), "schema stays");
    assert_eq!(ok["fields"][0]["name"], json!("title"), "schema stays");
    let Call::Database { params, .. } = &effects[3].call else {
        panic!("database call expected");
    };
    assert_eq!(
        params[0],
        json!({"title": mask("buy milk"), "state": "open"})
    );
    let Call::Database { params, .. } = &effects[4].call else {
        panic!("database call expected");
    };
    assert_eq!(params[0]["filter"]["text"], json!(mask("call Ann")));
    let pattern = &params[0]["filter"]["re"]["$regularExpression"]["pattern"];
    assert_eq!(
        pattern,
        &json!(mask("^Ann Lee")),
        "a command is matched, not decoded"
    );
    assert_eq!(
        params[0]["$keys"],
        json!(["find", "filter", "lsid"]),
        "key names stay"
    );
    let uuid = json!({"base64": "EjRWeJCrze8SNFZ4kKvN7w==", "subType": "04"});
    assert_eq!(params[0]["lsid"]["id"]["$binary"], uuid, "a UUID stays");
    let doc = &effects[4].result()["ok"]["cursor"]["firstBatch"][0];
    assert_eq!(doc["_id"], json!({"$oid": "65a1b2c3d4e5f60718293a4b"}));
    assert_eq!(doc["text"], json!(mask("call Ann")));
    let pattern = &doc["re"]["$regularExpression"]["pattern"];
    assert_eq!(
        pattern,
        &json!("^Ann Lee"),
        "a typed value in a result stays"
    );
    assert_eq!(
        doc["blob"]["$binary"]["base64"],
        json!("aGVsbG8gd29ybGQ="),
        "binary data stays"
    );
    // A cache key and a hash field stay, so seeded replay writes the key that
    // the app reads. The values are masked.
    let Call::Cache { args, .. } = &effects[5].call else {
        panic!("cache call expected");
    };
    assert_eq!(
        args,
        &vec![
            json!("note:Jane Doe"),
            json!(mask("call Ann")),
            json!("EX"),
            json!("60")
        ]
    );
    let Call::Cache { args, .. } = &effects[6].call else {
        panic!("cache call expected");
    };
    assert_eq!(
        args,
        &vec![json!("h"), json!("first field"), json!(mask("a value"))]
    );
    // An environment value keeps its own rule (decision 208).
    assert_eq!(*effects[7].result(), json!({"ok": {"value": "eu west"}}));
    for effect in effects {
        assert_eq!(effect.call_key, effect.call.key(), "{:?}", effect.call);
    }
}

/// A form body is masked value by value. A random form stays raw, as replay
/// needs it, and so does a key or a path made from one (`keep` gives the
/// random value a fresh one), but not a text with other words in it.
#[test]
fn a_form_body_and_a_random_form() {
    let redactor = keyed(&[]);
    let random = Call::Random {
        bytes: 32,
        api: None,
    };
    let hex = "ab".repeat(32);
    let mut input = http_input("POST", &format!("/f/todos%2F7%2F{hex}"), Value::Null);
    if let Input::Http { body, .. } = &mut input {
        *body = Body::Text {
            text: "name=Ann%20Lee&n=2&tag=a%2Fb".into(),
        };
    }
    let effects = vec![Effect::new(0, random, json!({"ok": hex}))];
    let response = json!({"session": hex, "other": "cd".repeat(33),
        "key": format!("todos/7:{hex}"), "named": format!("Ann Lee/{hex}"),
        "json": format!(r#"{{"key":"todos/{hex}"}}"#)});
    let redacted = redactor.redact(capture_with(input, effects, response));
    let Input::Http { body, path, .. } = &redacted.target.input else {
        panic!("http input expected");
    };
    assert_eq!(path, &format!("/f/todos%2F7%2F{hex}"));
    let form = format!(
        "name={}&n=2&tag={}",
        redactor.mask("Ann Lee"),
        redactor.mask("a/b")
    );
    assert_eq!(body, &Body::Text { text: form });
    let Body::Json { value } = &redacted.expected.body else {
        panic!("json response expected");
    };
    assert_eq!(value["session"], json!(hex));
    assert_eq!(value["other"], json!(redactor.mask(&"cd".repeat(33))));
    assert_eq!(value["key"], json!(format!("todos/7:{hex}")));
    assert_eq!(
        value["named"],
        json!(redactor.mask(&format!("Ann Lee/{hex}")))
    );
    assert_eq!(value["json"], json!(format!(r#"{{"key":"todos/{hex}"}}"#)));
}

/// An error text keeps its words and the error identity, but a value that
/// default masking masked elsewhere is replaced in it.
#[test]
fn an_error_text_loses_masked_values_and_keeps_its_identity() {
    let redactor = keyed(&[]);
    let input = http_input("POST", "/todos", json!({"title": "buy milk"}));
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO todos (title) VALUES ($1)".into(),
        params: vec![json!("buy milk")],
    };
    let failed = json!({"error": {"message": "duplicate key: buy milk", "code": "23505"}});
    let mut capture = capture_with(input, vec![Effect::new(0, insert, failed)], Value::Null);
    let identity = ErrorIdentity {
        error_type: "DatabaseError".into(),
        frame: "src/db.ts:9".into(),
        route: "POST /todos".into(),
        function: "addTodo".into(),
        message: "cannot add buy milk: duplicate key".into(),
    };
    capture.target.outcome.error = Some(identity.clone());
    let redacted = redactor.redact(capture);
    let error = redacted.target.outcome.error.unwrap();
    let mask = redactor.mask("buy milk");
    assert_eq!(error.message, format!("cannot add {mask}: duplicate key"));
    assert!(error.same_identity(&identity));
    let result = &redacted.target.effects[0].result()["error"];
    assert_eq!(result["message"], json!(format!("duplicate key: {mask}")));
    assert_eq!(result["code"], json!("23505"));
}

#[test]
fn keep_paths_and_columns_leave_strings_raw() {
    let redactor = keyed(&["$.title", "$.items[*].sku", "$.note"]);
    let input = http_input(
        "POST",
        "/todos",
        json!({"title": "buy milk", "other": "buy milk", "items": [{"sku": "W 1", "n": "x y"}]}),
    );
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO public.todos (title, body) VALUES ($1, $2)".into(),
        params: vec![json!("buy milk"), json!("buy milk")],
    };
    let other = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO notes (title) VALUES ($1)".into(),
        params: vec![json!("buy milk")],
    };
    let rows = json!({"ok": {"rows": [{"t": "buy milk", "b": "buy milk"}], "origins": [
        {"table": "todos", "column": "title", "name": "t"},
        {"table": "todos", "column": "body", "name": "b"}]}});
    let select = Call::Database {
        system: System::Mysql,
        sql: "SELECT title, body FROM todos".into(),
        params: vec![],
    };
    let plain_rows = json!({"ok": {"rows": [{"title": "buy milk", "body": "buy milk"}]}});
    let cached = Call::Cache {
        command: "SET".into(),
        args: vec![
            json!("k"),
            json!(r#"{"deep":{"note":"call Ann","x":"call Ann"}}"#),
        ],
    };
    let effects = vec![
        Effect::new(0, insert, json!({"ok": {"rows": []}})),
        Effect::new(1, other, json!({"ok": {"rows": []}})),
        Effect::new(2, select.clone(), rows),
        Effect::new(3, select, plain_rows),
        Effect::new(4, cached, json!({"ok": "OK"})),
    ];
    let redacted = redactor.redact(capture_with(input, effects, Value::Null));
    let mask = redactor.mask("buy milk");
    let body = json_body(&redacted);
    let items = json!([{"sku": "W 1", "n": redactor.mask("x y")}]);
    assert_eq!(
        body,
        &json!({"title": "buy milk", "other": mask, "items": items})
    );
    let params = |at: usize| {
        redacted.target.effects[at]
            .call
            .statement()
            .unwrap()
            .2
            .to_vec()
    };
    // The last name of a path names a column, as for a field rule.
    assert_eq!(params(0), vec![json!("buy milk"), json!(mask)]);
    assert_eq!(params(1), vec![json!("buy milk")], "in any table");
    let rows = |at: usize| redacted.target.effects[at].result()["ok"]["rows"][0].clone();
    assert_eq!(
        rows(2),
        json!({"t": mask, "b": mask}),
        "by the name in the row"
    );
    assert_eq!(rows(3), json!({"title": "buy milk", "body": mask}));
    let Call::Cache { args, .. } = &redacted.target.effects[4].call else {
        panic!("cache call expected");
    };
    let text = format!(
        r#"{{"deep":{{"note":"call Ann","x":"{}"}}}}"#,
        redactor.mask("call Ann")
    );
    assert_eq!(args[1], json!(text));
}

/// A route rule keeps the request body of that route raw, also a text body,
/// but not its path, its headers, or the body of another route.
#[test]
fn a_route_rule_keeps_its_request_body() {
    let redactor = keyed(&[]);
    let text = |text: &str| Body::Text { text: text.into() };
    let mut input = http_input("POST", "/files/Ann%20Lee", Value::Null);
    if let Input::Http { body, headers, .. } = &mut input {
        *body = text("hello attachment");
        headers.push(("x-note".into(), "a b".into()));
    }
    let mut capture = capture_with(input, vec![], Value::Null);
    capture.target.name = "POST /files".into();
    let mut other = capture.target.clone();
    other.name = "POST /other".into();
    capture.prefix.push(other);
    let redacted = redactor.redact(capture);
    let Input::Http {
        body,
        headers,
        path,
        ..
    } = &redacted.target.input
    else {
        panic!("http input expected");
    };
    assert_eq!(body, &text("hello attachment"));
    assert_eq!(path, &format!("/files/{}", redactor.mask("Ann Lee")));
    assert_eq!(headers.last().unwrap().1, redactor.mask("a b"));
    let Input::Http { body, .. } = &redacted.prefix[0].input else {
        panic!("http input expected");
    };
    assert_eq!(body, &text(&redactor.mask("hello attachment")));
}

/// `keep` never unmasks: an email, a card, a secret name, and a person field
/// under a kept path keep their masks, because the rules run first.
#[test]
fn keep_never_unmasks_an_email_a_card_a_secret_or_a_person() {
    let redactor = keyed(&["$.profile", "$.contact", "$.card"]);
    let card = "4111111111111111";
    let input = http_input(
        "POST",
        "/profile",
        json!({"contact": "ann@corp.io", "card": card, "profile": {"password": "hunter22",
            "first_name": "Ann", "note": "call 212-555-0199 or ann@corp.io", "plain": "two words"}}),
    );
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO users (contact) VALUES ($1)".into(),
        params: vec![json!("ann@corp.io")],
    };
    let effects = vec![Effect::new(0, insert, json!({"ok": {"rows": []}}))];
    let redacted = redactor.redact(capture_with(input, effects, Value::Null));
    let email = redactor.mask("ann@corp.io");
    let body = json_body(&redacted);
    assert_eq!(body["contact"], json!(email));
    assert_eq!(body["card"], json!(redactor.mask(card)));
    let profile = &body["profile"];
    assert_eq!(profile["password"], json!(redactor.mask("hunter22")));
    assert_eq!(profile["first_name"], json!(redactor.mask("ann")));
    let note = format!("call {} or {email}", redactor.mask("+12125550199"));
    assert_eq!(profile["note"], json!(note));
    assert_eq!(profile["plain"], json!("two words"), "the kept rest stays");
    let params = redacted.target.effects[0]
        .call
        .statement()
        .unwrap()
        .2
        .to_vec();
    assert_eq!(params, vec![json!(email)]);
    assert_eq!(redacted.subjects.len(), 4, "{:?}", redacted.subjects);
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    for raw in ["ann@corp.io", card, "hunter22", "\"Ann\"", "555-0199"] {
        assert!(!text.contains(raw), "{raw} in {text}");
    }
    // A keep rule is a JSON path: a column alone is not one.
    for rule in ["title", "todos.title", "$."] {
        let config = format!("[app]\nstart = \"x\"\n[redact]\nkeep = [\"{rule}\"]\n");
        assert!(Config::parse(&config, "t").is_err(), "{rule}");
    }
}

/// Replay matches a live call against default masks in a header and a text
/// body (a body digest and an upload), and compare reads masks in headers and text bodies.
#[test]
fn replay_matches_and_compares_default_masks() {
    let redactor = keyed(&[]);
    let call = |name: &str| Call::Http {
        method: "PUT".into(),
        url: "http://s3.test/b/key".into(),
        headers: vec![("x-amz-content-sha256".into(), format!("{name} digest"))],
        body: Body::Text {
            text: format!("{name} body"),
        },
    };
    let effects = vec![Effect::new(
        0,
        call("Jane Doe"),
        json!({"ok": {"status": 200}}),
    )];
    let response = json!({"x": 1});
    let mut capture = capture_with(http_input("GET", "/", Value::Null), effects, response);
    capture.target.outcome.headers = vec![("x-msg".into(), "all good".into())];
    capture.target.outcome.body = Body::Text {
        text: "hello Jane".into(),
    };
    capture.expected = capture.target.outcome.clone();
    let redacted = redactor.redact(capture);
    let mut matcher = crate::matcher::Matcher::new(&redacted);
    let target = redacted.target.id.clone();
    let answer = matcher.answer(&target, &call("Ann Lee"));
    assert_eq!(answer.map(|(seq, _)| seq), Ok(0));
    let changed = Call::Http {
        method: "PUT".into(),
        url: "http://s3.test/c/x".into(),
        headers: vec![],
        body: Body::Empty,
    };
    assert!(
        crate::matcher::Matcher::new(&redacted)
            .answer(&target, &changed)
            .is_err()
    );
    let live = |header: &str, text: &str| {
        let body = Body::Text { text: text.into() };
        Outcome::new(200, vec![("x-msg".into(), header.into())], body, None)
    };
    let expected = &redacted.expected;
    let difference =
        |actual: &Outcome, masker| crate::compare::compared(expected, actual, &[], masker).err();
    // Without the key, text that is not raw by default cannot be read.
    assert_eq!(difference(&live("all ok", "other text"), None), None);
    assert_eq!(
        difference(&live("all good", "hello Jane"), Some(&redactor)),
        None
    );
    let changed = difference(&live("all bad", "hello Jane"), Some(&redactor));
    assert_eq!(changed.as_deref(), Some("header x-msg changed"));
    let changed = difference(&live("all good", "hello Ann"), Some(&redactor));
    assert_eq!(changed.as_deref(), Some("body changed"));
    // Text made from a mask cannot be masked again, so it matches.
    let made = format!("hello {}", redactor.mask("Jane"));
    assert_eq!(difference(&live("all good", &made), Some(&redactor)), None);
}

/// A kept success check holds default masks and no key. A wrong row gives
/// another mask and a changed verdict, and so does a fix that reads another
/// row. A greeting that the app makes from a mask cannot be compared, and
/// the detail says so.
#[test]
fn a_kept_check_sees_a_string_from_another_row() {
    let redactor = keyed(&[]);
    let rows = json!({"ok": {"rows": [{"address": "12 Main St"}, {"address": "9 Elm St"}]}});
    let select = Call::Database {
        system: System::Postgres,
        sql: "SELECT address FROM homes".into(),
        params: vec![],
    };
    let effects = vec![Effect::new(0, select, rows)];
    let response = json!({"address": "12 Main St", "note": "Dear 12 Main St"});
    let input = http_input("GET", "/homes/1", Value::Null);
    let mut kept = redactor.redact(capture_with(input, effects, response));
    kept.mask_key = None;
    let stored = &kept.target.effects[0].result()["ok"]["rows"];
    let (right, wrong) = (stored[0]["address"].clone(), stored[1]["address"].clone());
    assert!(is_masked(right.as_str().unwrap()) && right != wrong);
    let verdict = |address: &Value, note: String| {
        let body = Body::Json {
            value: json!({"address": address, "note": note}),
        };
        let end = crate::compare::ReplayEnd::Outcome {
            outcome: Outcome::new(200, vec![], body, None),
            handled: true,
            peak_memory_bytes: None,
        };
        crate::compare::compare(&kept, &end, &[])
    };
    let note = kept.expected.body.clone();
    let Body::Json { value: note } = note else {
        panic!("json body expected");
    };
    let note = note["note"].as_str().unwrap().to_owned();
    let same = verdict(&right, note.clone());
    assert_eq!(same.verdict, Verdict::Same, "{}", same.detail);
    assert_eq!(same.detail, "outcome is the same");
    let made = verdict(&right, format!("Dear {}", right.as_str().unwrap()));
    assert_eq!(made.verdict, Verdict::Same);
    assert!(
        made.detail.contains("could not be compared"),
        "{}",
        made.detail
    );
    let wrong_row = verdict(&wrong, note.clone());
    assert_eq!(wrong_row.verdict, Verdict::Changed, "{}", wrong_row.detail);
    assert!(
        wrong_row.detail.starts_with("$.address"),
        "{}",
        wrong_row.detail
    );
    // A fix that reads the note from the other row changes it too.
    let fixed = verdict(&right, wrong.as_str().unwrap().to_owned());
    assert_eq!(fixed.verdict, Verdict::Changed, "{}", fixed.detail);
}

/// Compare reads default masks in JSON text inside a JSON body: the app
/// prints a result header that replay makes again (mysql2 `info`).
#[test]
fn compare_reads_masks_in_json_text_of_a_json_body() {
    let redactor = keyed(&[]);
    let printed = |info: &str| json!({"json": format!(r#"{{"info":"{info}","rows":0}}"#)});
    let response = printed("Rows matched: 0");
    let capture = capture_with(http_input("GET", "/", Value::Null), vec![], response);
    let redacted = redactor.redact(capture);
    let live = |value: Value| Outcome::new(200, vec![], Body::Json { value }, None);
    let difference = |value| {
        crate::compare::compared(&redacted.expected, &live(value), &[], Some(&redactor)).err()
    };
    assert_eq!(difference(printed("Rows matched: 0")), None);
    let changed = difference(printed("Rows matched: 1"));
    assert!(changed.is_some(), "the key reads the value under a mask");
    let unkeyed = crate::compare::compared(
        &redacted.expected,
        &live(printed("Rows matched: 1")),
        &[],
        None,
    )
    .err();
    assert_eq!(unkeyed, None, "without the key it cannot be read");
    let other = json!({"json": r#"{"info":"Rows matched: 0","rows":1}"#});
    assert!(difference(other).is_some(), "a raw value changed");
}

/// The digest of JWT claims is the same in record (the value) and in replay
/// (its default mask), and a plain claim still counts.
#[test]
fn a_crypto_json_digest_reads_default_masks_as_their_values() {
    let redactor = keyed(&[]);
    let claims = |name: &str, sub: &str| format!(r#"{{"name":"{name}","sub":"{sub}","exp":9}}"#);
    let masked = redactor.mask("Jane Doe");
    let record = redactor.crypto_json_digest(&claims("Jane Doe", "7"));
    assert_eq!(record, redactor.crypto_json_digest(&claims(&masked, "7")));
    assert_ne!(
        record,
        redactor.crypto_json_digest(&claims("Jane Doe", "8"))
    );
}

/// A kept check from before default masking (raw strings) still matches and
/// compares as before.
#[test]
fn an_old_capture_with_raw_strings_replays_as_before() {
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO todos (title) VALUES ($1)".into(),
        params: vec![json!("buy milk")],
    };
    let effects = vec![Effect::new(0, insert.clone(), json!({"ok": {"rows": []}}))];
    let old = capture_with(
        http_input("POST", "/t", Value::Null),
        effects,
        json!({"t": "buy milk"}),
    );
    let mut matcher = crate::matcher::Matcher::new(&old);
    assert!(matcher.answer(&old.target.id, &insert).is_ok());
    let actual = Outcome::new(
        200,
        vec![],
        Body::Json {
            value: json!({"t": "buy milk"}),
        },
        None,
    );
    assert_eq!(
        crate::compare::compared(&old.expected, &actual, &[], None).err(),
        None
    );
    let other = Outcome::new(
        200,
        vec![],
        Body::Json {
            value: json!({"t": "buy eggs"}),
        },
        None,
    );
    assert!(crate::compare::compared(&old.expected, &other, &[], None).is_err());
}

/// The cost of default masking: the raw test and the mask of one string, in
/// a release build. Run with `cargo test -p reproit-engine --release --
/// --ignored default_mask_cost --nocapture`.
#[test]
#[ignore = "a micro benchmark"]
fn default_mask_cost() {
    use std::hint::black_box;
    use std::time::Instant;
    const ROUNDS: u32 = 1_000_000;
    let redactor = keyed(&[]);
    let texts = ["open", "2026-12-07T10:30:00Z", "buy milk and eggs", UUID];
    for text in texts {
        let start = Instant::now();
        for _ in 0..ROUNDS {
            black_box(stays_raw(black_box(text)));
        }
        let raw = start.elapsed() / ROUNDS;
        let start = Instant::now();
        for _ in 0..ROUNDS {
            black_box(redactor.mask(black_box(text)));
        }
        println!(
            "{text:?}: raw test {raw:?}, mask {:?}",
            start.elapsed() / ROUNDS
        );
    }
    // The mask before decision 244 set up the HMAC key for each value.
    let start = Instant::now();
    for _ in 0..ROUNDS {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&[9; 32]).unwrap();
        hmac::Mac::update(&mut mac, black_box(b"buy milk and eggs"));
        black_box(hmac::Mac::finalize(mac));
    }
    println!("HMAC with a new key state: {:?}", start.elapsed() / ROUNDS);
    let items = vec!["a b"; 20];
    let rows = vec![json!({"t": "x y", "s": "open"}); 20];
    let capture = capture_with(
        http_input(
            "POST",
            "/todos",
            json!({"title": "buy milk", "items": items}),
        ),
        vec![],
        json!({"title": "buy milk", "rows": rows}),
    );
    let start = Instant::now();
    for _ in 0..10_000 {
        black_box(redactor.redact(black_box(capture.clone())));
    }
    println!(
        "redact of a capture with 62 strings: {:?}",
        start.elapsed() / 10_000
    );
}

/// Decision 277: a request that no route took is named by its path, and an
/// Express or Fastify crash by its request line. The name, the error route,
/// and the request ID get the masks of the input. A template keeps its code.
#[test]
fn an_unrouted_name_gets_the_masks_of_its_path() {
    let path = "/customers/Jane%20Doe/orders?note=Jane%20Doe";
    let mut input = http_input("GET", path, Value::Null);
    if let Input::Http { headers, .. } = &mut input {
        headers.push(("x-request-id".into(), "Jane Doe asked".into()));
    }
    let mut capture = capture_with(input, vec![], Value::Null);
    let error = ErrorIdentity {
        error_type: "http_500".into(),
        route: format!("GET {path}"),
        ..ErrorIdentity::default()
    };
    capture.target.outcome = Outcome::new(500, vec![], Body::Empty, Some(error));
    capture.expected = capture.target.outcome.clone();
    capture.target.name = format!("GET {path}");
    capture.request_id = Some("Jane Doe asked".into());
    let mut routed = capture.clone();
    routed.target.name = "GET /customers/:name/orders".into();
    let redacted = keyed(&[]).redact(capture);
    let Input::Http { path: masked, .. } = &redacted.target.input else {
        panic!("http input expected");
    };
    assert_eq!(redacted.target.name, format!("GET {masked}"));
    for text in [
        &redacted.target.name,
        &redacted.expected.error.as_ref().unwrap().route,
        &redacted.target.outcome.error.as_ref().unwrap().route,
        redacted.request_id.as_ref().unwrap(),
    ] {
        assert!(!text.contains("Jane"), "{text}");
    }
    // The name without the query, as the Rust SDK and Express name it.
    let mut bare = redacted.clone();
    bare.target.name = format!("GET {}", path.split('?').next().unwrap());
    let bare = keyed(&[]).redact(bare);
    assert!(!bare.target.name.contains("Jane"), "{}", bare.target.name);
    let routed = keyed(&[]).redact(routed);
    assert_eq!(routed.target.name, "GET /customers/:name/orders");
}
