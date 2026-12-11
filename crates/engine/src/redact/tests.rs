use reproit_record::config::Redact;
use reproit_record::{Effect, encode_capture};
use serde_json::json;

use super::*;
use crate::test_support::{capture_with, http_input};
use reproit_record::System;

impl Redactor {
    pub fn with_test_key(key: [u8; 32], fields: Vec<JsonPath>) -> Redactor {
        let rules = Redact {
            fields,
            ..Redact::default()
        };
        Redactor {
            key_id: None,
            ..Redactor::with_key(rules, Some(key))
        }
    }
}

fn redactor() -> Redactor {
    let fields = ["$.email", "$.password", "$.token"]
        .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
        .to_vec();
    Redactor::with_test_key([7; 32], fields)
}

#[test]
fn secrets_are_masked_everywhere_and_capture_stays_valid() {
    let email = "alice@example.com";
    let token = "eyJhbGciOiJIUzI1NiJ9.e30.c2ln";
    let mut input = http_input(
        "POST",
        "/login",
        json!({"email": email, "password": "hunter22"}),
    );
    if let Input::Http { headers, .. } = &mut input {
        headers.push(("authorization".into(), format!("Bearer {token}")));
    }
    let effects = vec![
        Effect::new(
            0,
            Call::Database {
                system: System::Postgres,
                sql: "SELECT * FROM users WHERE email = $1".into(),
                params: vec![json!(email)],
            },
            json!({"rows": [{"id": 1, "email": email}]}),
        ),
        Effect::new(
            1,
            Call::Env {
                name: "JWT_SECRET".into(),
            },
            json!({"ok": {"value": "jwt-key-1"}}),
        ),
        Effect::new(
            2,
            Call::Crypto {
                op: "jwt_verify".into(),
                input_digest: digest(token.as_bytes()),
                key_digest: digest(b"jwt-key-1"),
            },
            json!({"ok": true}),
        ),
    ];
    let capture = capture_with(input, effects, json!({"token": token, "email": email}));
    let redacted = redactor().redact(capture);
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    for secret in [email, token, "hunter22", "jwt-key-1"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let Call::Crypto {
        input_digest,
        key_digest,
        ..
    } = &redacted.target.effects[2].call
    else {
        panic!("crypto call expected");
    };
    assert_eq!(input_digest, &redactor().mask(token));
    assert_eq!(key_digest, &redactor().mask("jwt-key-1"));
}

fn effect(seq: u32, call: Call, result: Value) -> Effect {
    Effect::new(seq, call, result)
}

/// Regression (step 13 adoption trial): `password_hash`, `reset_token`,
/// `x-access-token`, `x-session-id`, and `?access_token=` were stored,
/// and `[redact] fields` and headers had no effect on them.
#[test]
fn secret_names_are_masked_wherever_they_appear() {
    let rules = Redact {
        fields: vec![JsonPath::try_from("$.email".to_owned()).unwrap()],
        headers: vec!["X-Tenant-Key".into()],
        ..Redact::default()
    };
    let redactor = Redactor::new(rules);
    let path = "/me?access_token=qs_SECRET_token_abc123&page=2&email=bob%40corp.io";
    let mut input = http_input(
        "POST",
        path,
        json!({"user": {"accessToken": "body-tok-1234"},
        "token_count": 5}),
    );
    if let Input::Http { headers, .. } = &mut input {
        headers.push(("x-access-token".into(), "hdr_SECRET_xaccess_999".into()));
        headers.push(("X-Session-Id".into(), "sess_SECRET_777".into()));
        headers.push(("x-tenant-key".into(), "tenant-key-3333".into()));
    }
    let row = json!({"id": 1, "password_hash": "$2b$10$hashhashhash", "email": "bob@corp.io",
        "reset_token": "rst_live_abcdef"});
    let http = Call::Http {
        method: "POST".into(),
        url: "https://pay.test/charge?api_key=out-key-4321&mode=live".into(),
        headers: vec![("X-Api-Token".into(), "out-hdr-8765".into())],
        body: Body::Json {
            value: json!({"card": {"cvc": "321"}}),
        },
    };
    let effects = vec![
        effect(
            0,
            Call::Database {
                system: System::Postgres,
                sql: "SELECT * FROM users".into(),
                params: vec![],
            },
            json!({"ok": {"rows": [row]}}),
        ),
        effect(
            1,
            Call::Cache {
                command: "HGETALL".into(),
                args: vec![json!("s")],
            },
            json!({"ok": {"Session": "cache-sess-5678"}}),
        ),
        effect(
            2,
            http,
            json!({"ok": {"status": 200,
            "headers": [["x-session-id", "resp-sess-1111"]],
            "body": {"encoding": "json", "value": {"client_secret": "up-secret-2222"}}}}),
        ),
    ];
    let mut capture = capture_with(
        input,
        effects,
        json!({"token_type": "Bearer", "reset_token": "rst_live_abcdef"}),
    );
    capture.target.outcome.headers =
        vec![("x-access-token".into(), "hdr_SECRET_xaccess_999".into())];
    // `reproit list` shows the name, which can be the request line.
    capture.target.name = format!("GET {path}");
    let redacted = redactor.redact(capture);
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    for secret in [
        "qs_SECRET_token_abc123",
        "hdr_SECRET_xaccess_999",
        "sess_SECRET_777",
        "tenant-key-3333",
        "body-tok-1234",
        "hashhashhash",
        "rst_live_abcdef",
        "bob%40corp.io",
        "bob@corp.io",
        "cache-sess-5678",
        "out-key-4321",
        "out-hdr-8765",
        "\"321\"",
        "resp-sess-1111",
        "up-secret-2222",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    for kept in [
        "\"token_type\":\"Bearer\"",
        "\"token_count\":5",
        "page=2",
        "mode=live",
    ] {
        assert!(text.contains(kept), "{kept} changed: {text}");
    }
    let Input::Http { path, .. } = &redacted.target.input else {
        panic!("http input expected");
    };
    let email = redactor.mask("bob@corp.io");
    assert!(path.ends_with(&format!("&email={email}")), "{path}");
    // The same email in the row gets the same mask, so replay matches.
    assert_eq!(
        redacted.target.effects[0].result()["ok"]["rows"][0]["email"],
        json!(email)
    );
}

/// Regression (step 13 adoption trial): the email in `jwt.verify` claims
/// stayed raw when the token was issued before the process started.
#[test]
fn field_rules_apply_to_crypto_results() {
    let crypto = Call::Crypto {
        op: "jwt_verify".into(),
        input_digest: digest(b"t"),
        key_digest: digest(b"k"),
    };
    let claims = json!({"ok": {"claims": {"sub": "24", "email": "user24@corp.io"}}});
    let input = http_input("GET", "/x", Value::Null);
    let capture = capture_with(input, vec![effect(0, crypto, claims)], json!({"sub": "24"}));
    let redacted = redactor().redact(capture);
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    assert!(!text.contains("user24@corp.io"), "{text}");
    assert!(text.contains("\"sub\":\"24\""), "{text}");
}

/// Regression (step 13 adoption trial): a `jwt.sign` output, a live
/// credential, was stored when no rule named the field that held it.
#[test]
fn a_signed_token_is_masked_everywhere() {
    let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI3In0.c2lnbmF0dXJl";
    let sign = Call::Crypto {
        op: "jwt_sign".into(),
        input_digest: digest(b"claims"),
        key_digest: digest(b"k"),
    };
    let input = http_input("POST", "/login", Value::Null);
    let effects = vec![effect(0, sign, json!({"ok": {"output": token}}))];
    let mut capture = capture_with(input, effects, json!({"jwt": token}));
    capture.target.outcome.headers = vec![("set-cookie".into(), format!("auth={token}; Path=/"))];
    let redactor = Redactor::new(Redact::default());
    let redacted = redactor.redact(capture);
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    assert!(!text.contains(token), "{text}");
    // The app gets the recorded mask in replay and returns it.
    let mask = json!(redactor.mask(token));
    assert_eq!(redacted.target.effects[0].result()["ok"]["output"], mask);
    let Body::Json { value } = &redacted.target.outcome.body else {
        panic!("json body expected");
    };
    assert_eq!(value["jwt"], mask);
}

/// Regression (step 13 adoption trial): the JWT claims held the real
/// email in record and its mask in replay, so replay of unchanged code
/// diverged at `jwt_sign`.
#[test]
fn a_crypto_json_digest_is_the_same_in_record_and_replay() {
    let fields = vec![JsonPath::try_from("$.email".to_owned()).unwrap()];
    let rules = Redact {
        fields,
        ..Redact::default()
    };
    let record = Redactor::new(rules.clone());
    let email = "alice@corp.io";
    let row = json!({"t": "effect", "id": "h1", "call": {"kind": "database",
        "call": {"sql": "SELECT 1", "params": []}},
        "result": {"ok": {"rows": [{"email": email}]}}});
    record.journal(row.to_string().as_bytes(), false).unwrap();
    let claims = |email: &str| {
        json!({"options": {"expiresIn": "1h"}, "payload": {"sub": 1, "email": email,
            "alias": email, "session_id": "constant-in-code"}})
        .to_string()
    };
    // Replay has no recorder: the rules alone, with another key.
    let replay = Redactor::new(rules);
    let masked = record.mask(email);
    assert_eq!(
        record.crypto_json_digest(&claims(email)),
        replay.crypto_json_digest(&claims(&masked))
    );
    assert_ne!(
        record.crypto_json_digest(&claims(email)),
        record.crypto_json_digest(&claims("bob@corp.io").replace("\"sub\":1", "\"sub\":2"))
    );
    // Claims with nothing to redact keep their digest, so older
    // captures still replay.
    let plain = r#"{"options":{"noTimestamp":true},"payload":{"role":"admin","sub":"16"}}"#;
    assert_eq!(record.crypto_json_digest(plain), digest(plain.as_bytes()));
    // A session ID is a credential and often random: its value does not
    // change the digest, so a kept check can get a fresh one.
    let session = |sid: &str| format!(r#"{{"payload":{{"sid":"{sid}","sub":"16"}}}}"#);
    assert_eq!(
        record.crypto_json_digest(&session("73d8a7c3-531d-4049-af96-cbf7e13c2770")),
        record.crypto_json_digest(&session("abababab-abab-4bab-abab-abababababab"))
    );
    assert_eq!(record.crypto_json_digest("not json"), digest(b"not json"));
}

#[test]
fn url_password_is_a_secret() {
    assert_eq!(
        url_password("postgres://todo:pw-123@db:5432/x"),
        Some("pw-123")
    );
    assert_eq!(url_password("http://host/path"), None);
}

fn keyed(fields: &[&str]) -> Redactor {
    let fields = fields
        .iter()
        .map(|f| JsonPath::try_from((*f).to_owned()).unwrap());
    let rules = Redact {
        fields: fields.collect(),
        ..Redact::default()
    };
    Redactor::with_key(rules, checked_key(&[9; 32]).ok())
}

/// Regression (step 13 adoption trial 8): nothing mapped a person to the
/// captures that hold them, also through another user's prefix.
#[test]
fn subjects_are_the_field_rule_masks_of_the_whole_capture() {
    let input = http_input(
        "POST",
        "/login?email=carol%40corp.io",
        json!({"email": "bob@corp.io"}),
    );
    let row = json!({"ok": {"rows": [{"email": "dan@corp.io", "session_id": "s-123456"}]}});
    let call = Call::Database {
        system: System::Postgres,
        sql: "SELECT 1".into(),
        params: vec![],
    };
    let mut capture = capture_with(input, vec![Effect::new(0, call, row)], Value::Null);
    let mut earlier = capture.target.clone();
    earlier.id = "h0".to_owned().try_into().unwrap();
    earlier.input = http_input("POST", "/login", json!({"email": "alice@corp.io"}));
    earlier.effects = vec![];
    capture.prefix.push(earlier);
    let redactor = keyed(&["$.email"]);
    let redacted = redactor.redact(capture.clone());
    let hex = |value: &str| mask_hex(&redactor.mask(value)).unwrap().to_owned();
    let mut expected: Vec<String> = [
        "alice@corp.io",
        "bob@corp.io",
        "carol@corp.io",
        "dan@corp.io",
    ]
    .map(hex)
    .to_vec();
    expected.sort();
    assert_eq!(redacted.subjects, expected, "a secret name is no subject");
    assert_eq!(redacted.mask_key.as_deref(), redactor.key_id());
    encode_capture(&redacted).unwrap();
    // The journal holds masks: they are still subjects, but the key that
    // made them is not known.
    let mut journaled = redacted.clone();
    journaled.crash = Some(reproit_record::Crash {
        source: reproit_record::CrashSource::Crashed,
        kind: reproit_record::CrashKind::Unknown,
        memory_limit_bytes: None,
        peak_memory_bytes: None,
    });
    let again = redactor.redact(journaled);
    assert_eq!((again.subjects, again.mask_key), (expected, None));
    // A key per process gives no index.
    let process = Redactor::with_key(redactor.rules.clone(), None).redact(capture);
    assert_eq!((process.subjects, process.mask_key), (vec![], None));
}

/// Regression (step 13 acceptance): the value `attachments` from the
/// environment replaced the table name `attachments` in the column origins
/// of a database result, so seeded replay found no such table.
#[test]
fn an_environment_value_leaves_table_names_in_database_results() {
    // A secret name, so the value is masked and scrubbed (trial 16).
    let env = Call::Env {
        name: "S3_SECRET".into(),
    };
    let database = Call::Database {
        system: System::Postgres,
        sql: "SELECT object_key FROM attachments".into(),
        params: vec![],
    };
    let origins = json!([{"column": "object_key", "name": "object_key", "table": "attachments"}]);
    let rows = json!([["attachments/1"]]);
    let effects = vec![
        effect(0, env, json!({"ok": {"value": "attachments"}})),
        effect(
            1,
            database,
            json!({"ok": {"origins": origins, "rows": rows}}),
        ),
    ];
    let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
    let redacted = Redactor::new(Redact::default()).redact(capture);
    let result = &redacted.target.effects[1].result()["ok"];
    assert_eq!(result["origins"], origins);
    assert_ne!(
        result["rows"], rows,
        "an environment value in a row is still masked"
    );
}

/// Regression (trial 10): a `$.name` rule masked the column called
/// `name` in the `fields` metadata of a `pg` result. The scrub then put
/// that mask in place of every `"name"` key in a cached JSON value, so
/// replay of the unchanged app diverged at the cache `SET`.
#[test]
fn a_field_rule_leaves_column_names_and_cached_json_keys() {
    let database = Call::Database {
        system: System::Postgres,
        sql: "SELECT sku, name FROM products".into(),
        params: vec![],
    };
    let fields = json!([{"dataTypeID": 25, "name": "sku"}, {"dataTypeID": 25, "name": "name"}]);
    let rows = json!([{"sku": "MUG-01", "name": "Ann Example"}]);
    let cached = r#"{"sku":"MUG-01","name":"Ann Example"}"#;
    let set = Call::Cache {
        command: "SET".into(),
        args: vec![json!("product:MUG-01"), json!(cached)],
    };
    let effects = vec![
        effect(0, database, json!({"ok": {"fields": fields, "rows": rows}})),
        effect(1, set, json!({"ok": "OK"})),
    ];
    let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
    let rule = JsonPath::try_from("$.name".to_owned()).unwrap();
    let redacted = Redactor::with_test_key([7; 32], vec![rule]).redact(capture);
    let result = &redacted.target.effects[0].result()["ok"];
    assert_eq!(result["fields"], fields);
    assert_ne!(result["rows"][0]["name"], json!("Ann Example"));
    let Call::Cache { args, .. } = &redacted.target.effects[1].call else {
        panic!("a cache call");
    };
    let arg = args[1].as_str().unwrap();
    assert!(arg.contains(r#""name":"#), "{arg}");
    assert!(!arg.contains("Ann Example"), "{arg}");
}

/// A failed `pg` query by `id = 'NaN'`, and a row with a name, under a
/// `$.name` rule.
fn postgres_error_capture() -> (Capture, Redactor) {
    let select = |sql: &str| Call::Database {
        system: System::Postgres,
        sql: sql.into(),
        params: vec![],
    };
    let error = json!({"name": "error", "code": "22P02",
        "message": "invalid input syntax for type integer: \"NaN\""});
    let rows = json!({"ok": {"rows": [{"name": "Zendaya Example"}]}});
    let effects = vec![
        effect(0, select("SELECT name FROM users"), rows),
        effect(
            1,
            select("SELECT * FROM users WHERE id = 'NaN'"),
            json!({"error": error}),
        ),
    ];
    let input = http_input("GET", "/users/NaN", Value::Null);
    let mut capture = capture_with(input, effects, Value::Null);
    capture.label = reproit_record::Label::Failure;
    capture.target.outcome = Outcome::new(500, vec![], Body::Empty, Some(thrown("error")));
    capture.expected = capture.target.outcome.clone();
    let rule = JsonPath::try_from("$.name".to_owned()).unwrap();
    (capture, Redactor::with_test_key([7; 32], vec![rule]))
}

/// The error that the app throws from a failed query: the SDK gives it
/// the recorded name.
fn thrown(name: &str) -> reproit_record::ErrorIdentity {
    reproit_record::ErrorIdentity {
        error_type: name.into(),
        frame: "server.js:45".into(),
        route: "GET /users/:id".into(),
        function: "loadUser".into(),
        message: "invalid input syntax".into(),
    }
}

/// Regression (trial 14): a `$.name` rule masked the name `error` of
/// each Postgres error. Replay threw the error with the mask as its name,
/// so the unchanged app gave `different_failure`.
#[test]
fn a_postgres_error_with_a_name_rule_still_fails_in_replay() {
    let (capture, redactor) = postgres_error_capture();
    let redacted = redactor.redact(capture);
    let rows = &redacted.target.effects[0].result()["ok"]["rows"];
    assert!(is_masked(rows[0]["name"].as_str().unwrap()), "{rows}");
    let error = &redacted.target.effects[1].result()["error"];
    let outcome = Outcome::new(
        500,
        vec![],
        Body::Empty,
        Some(thrown(error["name"].as_str().unwrap())),
    );
    let end = crate::compare::ReplayEnd::Outcome {
        outcome,
        handled: true,
        peak_memory_bytes: None,
    };
    let verdict = crate::compare::compare(&redacted, &end, &[]).verdict;
    assert_eq!(verdict, reproit_record::Verdict::StillFails, "{error}");
}

/// Regression (trial 14): the masked error name `error` was a secret,
/// so the scrub replaced the word in other text, in the capture and in
/// each later journal record (`total_redacted-..._replies`).
#[test]
fn a_name_rule_leaves_the_word_error_in_other_text() {
    let (mut capture, redactor) = postgres_error_capture();
    let info = Call::Cache {
        command: "INFO".into(),
        args: vec![json!("stats")],
    };
    let reply = json!({"ok": "# Stats\r\ntotal_error_replies:0\r\n"});
    capture
        .target
        .effects
        .push(effect(2, info.clone(), reply.clone()));
    let redacted = redactor.redact(capture.clone());
    // The default mask is of the reply as it was (decision 244).
    let masked = json!({"ok": redactor.mask(reply["ok"].as_str().unwrap())});
    assert_eq!(*redacted.target.effects[2].result(), masked);
    for effect in &capture.target.effects {
        let mut record = json!({"t": "effect", "id": "h1", "result": effect.result()});
        record["call"] = serde_json::to_value(&effect.call).unwrap();
        let json = record.to_string();
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        if effect.call == info {
            assert_eq!(String::from_utf8_lossy(&out), json);
        }
    }
}

/// Regression (step 13 acceptance): the login's session UUID came from a
/// raw random result, but its mask replaced it in the cache key, so strict
/// replay of the unchanged app diverged at the cache `SET`.
#[test]
fn a_session_id_from_a_random_result_stays_raw() {
    let random = Call::Random {
        bytes: 16,
        api: Some("crypto.randomUUID".into()),
    };
    let uuid = "239c442a-fbb5-42c2-85d1-a273747a705f";
    let key = format!("session:{uuid}");
    let set = Call::Cache {
        command: "SET".into(),
        args: vec![json!(key), json!("474")],
    };
    let verify = Call::Crypto {
        op: "jwt_verify".into(),
        input_digest: "sha256:x".into(),
        key_digest: "sha256:y".into(),
    };
    let claims = json!({"ok": {"claims": {"sid": uuid, "sub": "474"}}});
    let effects = vec![
        effect(0, random, json!({"ok": "239c442afbb502c245d1a273747a705f"})),
        effect(1, set.clone(), json!({"ok": "OK"})),
        effect(2, verify.clone(), claims.clone()),
    ];
    let capture = capture_with(
        http_input("POST", "/login", Value::Null),
        effects,
        Value::Null,
    );
    let redacted = Redactor::new(Redact::default()).redact(capture);
    assert_eq!(redacted.target.effects[1].call, set);
    assert_eq!(*redacted.target.effects[2].result(), claims);
    // With no random result in the capture, the session ID is masked.
    let effects = vec![
        effect(0, set, json!({"ok": "OK"})),
        effect(1, verify, claims),
    ];
    let capture = capture_with(
        http_input("GET", "/todos", Value::Null),
        effects,
        Value::Null,
    );
    let text = String::from_utf8(
        encode_capture(&Redactor::new(Redact::default()).redact(capture)).unwrap(),
    )
    .unwrap();
    assert!(!text.contains(uuid), "{text}");
}

#[test]
fn a_new_outcome_gets_the_masks_of_record() {
    const STAMP: u64 = 1_796_315_793_713;
    let redactor = Redactor::with_key(Redact::default(), checked_key(&[7; 32]).ok());
    let mask = redactor.mask(&STAMP.to_string());
    let random = BTreeSet::from(["0123456789abcdef".to_owned()]);
    let value = json!({
        "at": STAMP,
        "text": format!("at {STAMP}"),
        "email": "ann@corp.io",
        "random": "0123456789abcdef",
        "n": 7,
    });
    let outcome = Outcome::new(200, vec![], Body::Json { value }, None);
    let (masked, subjects) = redactor.redact_outcome(outcome, &random);
    let Body::Json { value } = &masked.body else {
        panic!("{:?}", masked.body);
    };
    assert_eq!(value["at"], json!(mask));
    // Default masking masks the text whole, after the time in it (decision 244).
    assert_eq!(value["text"], json!(redactor.mask(&format!("at {mask}"))));
    assert_eq!(value["email"], json!(redactor.mask("ann@corp.io")));
    assert_eq!(value["random"], json!("0123456789abcdef"));
    assert_eq!(value["n"], json!(7));
    assert_eq!(masked.body_digest, masked.body.digest());
    assert_eq!(subjects.len(), 2, "{subjects:?}");
    // A mask stays as it is, so a second pass changes nothing.
    let (again, _) = redactor.redact_outcome(masked.clone(), &BTreeSet::new());
    assert_eq!(again, masked);
}

const CARD: &str = "4242424242424242";
const EXPIRY_NAMES: [&str; 8] = [
    "exp",
    "expiry",
    "exp_month",
    "exp_year",
    "card_exp",
    "cardExpiry",
    "expMonth",
    "card[exp]",
];

/// Regression (trial 15): the card expiry under `card.exp` stayed in clear.
/// Decision 197: a card expiry name hides a string or a number (in place)
/// only in an object that also holds a card number or a CVC. The card is
/// counted also when its own name or a field rule masks it first.
#[test]
fn a_card_expiry_is_masked_next_to_a_card() {
    let redactor = keyed(&["$.pay.pan"]);
    let masked = |value: &Value| value.as_str().is_some_and(is_masked);
    for name in EXPIRY_NAMES {
        let body = json!({
            "card": {"number": CARD, name: 12, "exp_year": 2030, "cvc": 123},
            "cvc_only": {"cvc": "123", name: "12/30"},
            "named": {"card_number": CARD, name: "12/30"},
            "pay": {"pan": CARD, name: [{"m": "12/30"}]},
            "text": format!(r#"{{"{name}":{{"m":"0630"}},"cvc":"1"}}"#),
            "card_text": format!(r#"{{"{name}":"0631","n":"{CARD}"}}"#),
        });
        let input = http_input("POST", &format!("/pay?number={CARD}&{name}=0130&p=2"), body);
        let capture = capture_with(input, vec![], Value::Null);
        let Input::Http { path, body, .. } = redactor.redact(capture).target.input else {
            panic!("http input expected");
        };
        let Body::Json { value } = body else {
            panic!("json body expected");
        };
        let card = &value["card"];
        for field in ["number", name, "exp_year", "cvc"] {
            assert!(masked(&card[field]), "{name} {field}: {value}");
        }
        assert!(masked(&value["cvc_only"][name]), "{name}: {value}");
        assert!(masked(&value["named"][name]), "{name}: {value}");
        assert!(masked(&value["pay"][name][0]["m"]), "{name}: {value}");
        let text = value["text"].as_str().unwrap();
        assert!(
            !text.contains("0630") && text.contains("redacted-"),
            "{name}: {text}"
        );
        let text = value["card_text"].as_str().unwrap();
        assert!(!text.contains("0631"), "{name}: {text}");
        assert!(
            !path.contains("0130") && path.ends_with("&p=2"),
            "{name}: {path}"
        );
    }
}

/// Decision 197: outside an object with a card, a card expiry name stays
/// raw. A JWT `exp` claim (RFC 7519) and `cache_expiry` are not cards, and a
/// card in a sibling object does not count.
#[test]
fn a_card_expiry_name_alone_stays_raw() {
    let redactor = redactor();
    for name in EXPIRY_NAMES {
        let body = json!({
            "claims": {"sub": "7", name: 1_735_689_600, "iat": 1_735_686_000},
            "cache": {"cache_expiry": "2026-01-01"},
            "order": {"card": {"number": CARD}, "other": {name: "1230"}},
            "text": format!(r#"{{"{name}":"0630","n":{{"cvc":"1"}}}}"#),
        });
        let input = http_input("POST", &format!("/pay?{name}=0130&p=2"), body.clone());
        let capture = capture_with(input, vec![], Value::Null);
        let Input::Http {
            path,
            body: redacted,
            ..
        } = redactor.redact(capture).target.input
        else {
            panic!("http input expected");
        };
        let Body::Json { value } = redacted else {
            panic!("json body expected");
        };
        assert_eq!(value["claims"], body["claims"], "{name}");
        assert_eq!(value["cache"], body["cache"], "{name}");
        assert_eq!(value["order"]["other"], body["order"]["other"], "{name}");
        let text = value["text"].as_str().unwrap();
        assert!(
            text.contains(&format!(r#""{name}":"0630""#)),
            "{name}: {text}"
        );
        assert!(
            path.ends_with(&format!("?{name}=0130&p=2")),
            "{name}: {path}"
        );
    }
    // The crypto JWT claim path: the digest still sees each `exp`.
    let claims = |exp: u64| format!(r#"{{"sub":"7","exp":{exp},"iat":1735686000}}"#);
    let digest = |exp| redactor.crypto_json_digest(&claims(exp));
    assert_ne!(digest(1_735_689_600), digest(1_735_689_601));
}

/// Decision 197: all pairs of one form body are one object, so a Stripe
/// form is masked whole, and a form with no card keeps its expiry. A SQL
/// statement's parameters are one object too.
#[test]
fn a_card_expiry_in_a_form_or_sql_is_masked_next_to_a_card() {
    let redactor = redactor();
    let form = |text: &str| Call::Http {
        method: "POST".into(),
        url: "https://pay.test/v1/tokens".into(),
        headers: vec![],
        body: Body::Text { text: text.into() },
    };
    let stripe =
        format!("card[number]={CARD}&card[exp_month]=12&card[exp_year]=2030&card[cvc]=123&page=2");
    let escaped = "card%5Bcvc%5D=123&card%5Bexp%5D=12%2F30";
    let plain = "cache_expiry=2026-01-01&exp=1735689600";
    let sql = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO cards (card_number, exp_month, note) VALUES ($1, $2, $3)".into(),
        params: vec![json!("x"), json!(12), json!("exp")],
    };
    let jwt = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO tokens (sub, exp) VALUES ($1, $2)".into(),
        params: vec![json!("7"), json!(1_735_689_600)],
    };
    let ok = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let effects = (0..).zip([form(&stripe), form(escaped), form(plain), sql, jwt]);
    let effects = effects
        .map(|(seq, call)| effect(seq, call, ok.clone()))
        .collect();
    let input = http_input("POST", "/pay", Value::Null);
    let redacted = redactor.redact(capture_with(input, effects, Value::Null));
    let calls: Vec<&Call> = redacted.target.effects.iter().map(|e| &e.call).collect();
    let text = |call: &Call| match call {
        Call::Http {
            body: Body::Text { text },
            ..
        } => text.clone(),
        other => panic!("form expected: {other:?}"),
    };
    let stripe = text(calls[0]);
    for pair in stripe.split('&').filter(|pair| !pair.starts_with("page=")) {
        assert!(is_masked(pair.split_once('=').unwrap().1), "{stripe}");
    }
    assert!(stripe.ends_with("&page=2"), "{stripe}");
    let escaped = text(calls[1]);
    assert!(
        !escaped.contains("12%2F30") && !escaped.contains("=123"),
        "{escaped}"
    );
    assert_eq!(text(calls[2]), plain);
    let Call::Database { params, .. } = calls[3] else {
        panic!("database call expected");
    };
    assert!(params[1].as_str().is_some_and(is_masked), "{params:?}");
    assert_eq!(params[2], json!("exp"));
    let Call::Database { params, .. } = calls[4] else {
        panic!("database call expected");
    };
    assert_eq!(params[1], json!(1_735_689_600));
}

/// Regression (decision 350): a secret URL was masked as a whole, with no
/// user, so pg read `PGUSER` in replay that it did not read in record. The
/// mask keeps the user, password, port, and path as fake parts, and holds no
/// real part of the URL. A secret `DATABASE_URL` gets this mask.
#[test]
fn a_secret_url_keeps_its_shape_with_fake_parts() {
    let real = [
        "shop",
        "hunter22",
        "db.internal",
        "5432",
        "orders",
        "sslmode",
    ];
    for (url, shape) in [
        (
            "postgres://shop:hunter22@db.internal:5432/orders?sslmode=require",
            "postgres://redacted:redacted@{}.invalid:1/redacted",
        ),
        (
            "mysql://shop:hunter22@db.internal/orders",
            "mysql://redacted:redacted@{}.invalid/redacted",
        ),
        (
            "redis://:hunter22@db.internal:5432",
            "redis://redacted:redacted@{}.invalid:1",
        ),
        (
            "redis://:hunter22@db.internal:5432/3",
            "redis://redacted:redacted@{}.invalid:1/0",
        ),
        (
            "mongodb://shop@db.internal/?authSource=orders",
            "mongodb://redacted@{}.invalid/redacted",
        ),
        (
            "https://db.internal/orders?token=hunter22",
            "https://{}.invalid/redacted",
        ),
    ] {
        let got = redactor().mask(url);
        let hex = mask_hex(&got).unwrap_or_else(|| panic!("{got} is not a mask"));
        assert_eq!(
            got,
            shape.replace("{}", &format!("redacted-{hex}")),
            "{url}"
        );
        assert_eq!(redactor().mask(&got), got, "{got} is masked once");
        for part in real {
            assert!(!got.contains(part), "{got} holds {part} of {url}");
        }
    }
    let env = Call::Env {
        name: "DATABASE_URL".into(),
    };
    let url = "postgres://shop:hunter22@db.internal:5432/orders";
    let effect = effect(0, env, json!({"ok": {"value": url}}));
    let capture = capture_with(
        http_input("GET", "/x", Value::Null),
        vec![effect],
        Value::Null,
    );
    let redacted = redactor().redact(capture);
    let got = &redacted.target.effects[0].result()["ok"]["value"];
    assert_eq!(got.as_str(), Some(redactor().mask(url).as_str()));
    // Not a URL: the whole mask, as before.
    assert!(mask_hex(&redactor().mask("host=db password=hunter22")).is_some());
}

/// Regression (trial 16): every environment value was masked, so a price
/// computed from `TAX_RATE` replayed as `NaN`. Only secret names and values
/// with a secret shape are masked now.
#[test]
fn only_secret_environment_values_are_masked() {
    // Fake tokens, built so that no scanner takes them for real ones.
    let github = format!("{}_{}", "ghp", "0123456789abcdefghij".repeat(2));
    let aws = format!("{}{}", "AKIA", "ABCDEFGHIJKLMNOP");
    let plain = [
        ("TAX_RATE", "0.08"),
        ("FEATURE_ON", "true"),
        ("PORT", "3000"),
        ("NODE_ENV", "production"),
        ("AWS_REGION", "eu-west-1"),
        ("PAYMENTS_URL", "http://payment-mock:4000/v1"),
        ("UPLOAD_DIR", "/var/lib/shop/uploads"),
        ("BUCKET", "shop-production-attachments"),
        ("ORDER_LIMIT", "123456789012345678901234"),
    ];
    let secret = [
        ("DATABASE_URL", "postgres://shop:hunter22@db:5432/shop"),
        ("REDIS_URL", "redis://:hunter22@cache:6379"),
        ("MSSQL", "Server=db;User Id=sa;Password=hunter22;"),
        ("PG_CONN", "host=db user=shop password=hunter22"),
        ("STRIPE_KEY", "short"),
        ("SESSION_SECRET", "abc"),
        ("DB_PASS", "x1"),
        ("GITHUB", github.as_str()),
        ("AWS_ID", aws.as_str()),
        ("SIGNER", "3f9a1c0b7e2d4f6a8b9c0d1e2f3a4b5c"),
        ("BLOB", "q8Zt2LmX9vR4wK7pN1sY6uE3"),
        // Personal data, masked by the PII pass, not the env rule. A reserved
        // test domain such as `example.com` stays.
        ("SUPPORT_EMAIL", "ops@shop-mail.io"),
    ];
    for (name, value) in plain.iter().chain(&secret) {
        let effect = effect(
            0,
            Call::Env {
                name: (*name).into(),
            },
            json!({"ok": {"value": value}}),
        );
        let capture = capture_with(
            http_input("GET", "/x", Value::Null),
            vec![effect],
            Value::Null,
        );
        let redacted = redactor().redact(capture);
        let got = &redacted.target.effects[0].result()["ok"]["value"];
        let masked = plain.iter().all(|(plain, _)| plain != name);
        assert_eq!(got != value, masked, "{name}={value} gave {got}");
    }
    let keep = Redact {
        keep_env: vec!["SIGNER".into()],
        ..Redact::default()
    };
    let signer = effect(
        0,
        Call::Env {
            name: "SIGNER".into(),
        },
        json!({"ok": {"value": "3f9a1c0b7e2d4f6a8b9c0d1e2f3a4b5c"}}),
    );
    let capture = capture_with(
        http_input("GET", "/x", Value::Null),
        vec![signer],
        Value::Null,
    );
    let kept = Redactor::new(keep).redact(capture);
    assert_eq!(
        kept.target.effects[0].result()["ok"]["value"],
        "3f9a1c0b7e2d4f6a8b9c0d1e2f3a4b5c"
    );
}

/// A MongoDB statement is JSON (step 15): secret names and field rules apply
/// to the values inside its command parameter, in a capture and in the
/// journal, and an operator keeps its shape. A Postgres JSON parameter is
/// read as before.
#[test]
fn a_mongodb_command_is_masked_inside_and_postgres_is_not() {
    let command = json!({"insert": "users", "documents": [{"name": "Carol",
        "password": "hunter2-secret", "token": "plain-token-1"}],
        "filter": {"email": {"$in": ["zoe@corpmail.io", 7]}}});
    let call = |system| Call::Database {
        system,
        sql: r#"{"collection":"users","db":"shop","op":"insert"}"#.into(),
        params: vec![command.clone()],
    };
    let reply = json!({"ok": {"reply": {"n": 1, "ok": 1}}});
    // Each in its own capture: the scrub replaces a masked value everywhere.
    let params = |system| {
        let effects = vec![effect(0, call(system), reply.clone())];
        let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
        match redactor().redact(capture).target.effects.remove(0).call {
            Call::Database { params, .. } => params[0].clone(),
            other => panic!("{other:?}"),
        }
    };
    let (mongo, postgres) = (params(System::Mongodb), params(System::Postgres));
    let masked = |value: &Value| value.as_str().is_some_and(is_masked);
    let user = &mongo["documents"][0];
    assert!(
        masked(&user["password"]) && masked(&user["token"]),
        "{mongo}"
    );
    assert_eq!(user["name"], "Carol");
    let listed = mongo["filter"]["email"]["$in"].as_array().unwrap();
    assert!(listed.len() == 2 && listed.iter().all(masked), "{mongo}");
    assert_eq!(postgres["documents"][0]["token"], "plain-token-1");
    // With no personal data, only the scan of secret names and rule keys
    // sends the journal record to the parse.
    let raw = json!({"password": "hunter2-secret", "token": "plain-token-1"});
    let mut call = call(System::Mongodb);
    if let Some(params) = call.params_mut() {
        *params = vec![json!({"insert": "users", "documents": [raw]})];
    }
    let record = journal_effect(&call, &reply);
    let journaled = redactor().journal(record.as_bytes(), false).unwrap();
    let journaled = String::from_utf8_lossy(&journaled);
    assert!(
        journaled.contains(r#""password":"redacted-"#),
        "{journaled}"
    );
    assert!(!journaled.contains("plain-token-1"), "{journaled}");
}

fn journal_effect(call: &Call, result: &Value) -> String {
    let call = serde_json::to_value(call).unwrap();
    json!({"t": "effect", "id": "h1", "seq": 0, "call": call, "result": result}).to_string()
}

/// The order body of trial 17, where a customer name and a shipping address
/// were clear with the default rules (decision 221).
fn trial_17_order() -> Value {
    json!({"customer_name": "Jane  Doe", "shipping_address": "1 Main St, Springfield",
        "product_name": "Blue Mug", "name": "Mug", "city": "Springfield", "quantity": 2})
}

/// Decision 221: person fields are masked with no `[redact]` rule, in the
/// subject form, and are subjects. The raw name in the response gets the
/// mask that replay sends in the request. Since decision 234 the bare
/// `name` next to `customer_name` is a subject too.
#[test]
fn trial_17_person_fields_are_masked_with_the_default_rules() {
    let redactor = Redactor::with_key(Redact::default(), checked_key(&[9; 32]).ok());
    let input = http_input("POST", "/orders", trial_17_order());
    let response = json!({"message": "Order for Jane  Doe", "product_name": "Blue Mug"});
    let redacted = redactor.redact(capture_with(input, vec![], response));
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("json body expected");
    };
    let name = redactor.mask("jane doe");
    assert_eq!(value["customer_name"], json!(name));
    assert!(
        is_masked(value["shipping_address"].as_str().unwrap()),
        "{value}"
    );
    assert_eq!(value["name"], json!(redactor.mask("mug")));
    // A product name is no person field: it gets only its default mask
    // (decision 244). A plain city stays raw.
    assert_eq!(value["product_name"], json!(redactor.mask("Blue Mug")));
    assert_eq!(value["city"], json!("Springfield"));
    let Body::Json { value: expected } = &redacted.expected.body else {
        panic!("json body expected");
    };
    let message = redactor.mask(&format!("Order for {name}"));
    assert_eq!(expected["message"], json!(message));
    assert!(
        redacted
            .subjects
            .contains(&mask_hex(&name).unwrap().to_owned())
    );
    assert_eq!(redacted.subjects.len(), 3, "{:?}", redacted.subjects);
}

/// The journal masks the same person fields with no rule and names their
/// subjects, in the Rust form of a body and in the raw bytes of Node.js.
#[test]
fn trial_17_person_fields_are_masked_in_the_journal() {
    use base64::Engine as _;
    let redactor = Redactor::with_key(Redact::default(), checked_key(&[9; 32]).ok());
    let order = trial_17_order().to_string();
    let raw = base64::engine::general_purpose::STANDARD.encode(&order);
    let rust = serde_json::to_value(http_input("POST", "/orders", trial_17_order())).unwrap();
    let node = json!({"kind": "http", "input": {"method": "POST", "path": "/orders",
        "headers": [["accept-encoding", "gzip"]],
        "body": {"raw": raw, "content_type": "application/json"}}});
    for input in [rust, node] {
        let begin = json!({"t": "begin", "id": "h1", "name": "POST /orders", "parent": null,
            "input": input});
        let begin = begin.to_string();
        let out = redactor.journal(begin.as_bytes(), false).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        for raw in ["Jane", "Main St"] {
            assert!(!text.contains(raw), "{raw} in {text}");
        }
        assert!(text.contains("Blue Mug"), "{text}");
        assert_eq!(redactor.journal_subjects(&out).len(), 3, "{text}");
    }
    // A record with no person field still takes the fast path, also with a
    // `gzip` header value, which holds `zip`.
    let plain = json!({"t": "begin", "id": "h1", "name": "GET /", "parent": null,
        "input": {"kind": "http", "input": {"method": "GET", "path": "/",
        "headers": [["accept-encoding", "gzip, deflate"]], "body": {"encoding": "empty"}}}});
    let plain = plain.to_string();
    let out = redactor.journal(plain.as_bytes(), false).unwrap();
    assert!(
        matches!(out, std::borrow::Cow::Borrowed(_)),
        "the record was parsed"
    );
}

/// Person fields in any case and separator, at any depth, in a form body,
/// in SQL parameters and result columns, and in JSON text. A value of under
/// `MIN_SCRUB_CHARS` is masked by its name alone.
#[test]
fn person_fields_are_masked_in_every_form() {
    let redactor = redactor();
    let body = json!({"order": {"customerName": "Ann Lee", "Last-Name": "Lee",
        "contact": {"ZIP": 12345, "date_of_birth": "1990-01-02"}}, "name": "Mug", "city": "Oslo"});
    let form = Call::Http {
        method: "POST".into(),
        url: "https://crm.test/people?FIRST_NAME=Al&page=2".into(),
        headers: vec![],
        body: Body::Text {
            text: "first_name=Al&Postal-Code=0150&city=Oslo&name=Mug".into(),
        },
    };
    let insert = Call::Database {
        system: System::Postgres,
        sql: "INSERT INTO people (full_name, street, city) VALUES ($1, $2, $3)".into(),
        params: vec![json!("Bo"), json!("Kirkeveien 1"), json!("Oslo")],
    };
    let select = Call::Database {
        system: System::Postgres,
        sql: "SELECT given_name, city, name FROM people".into(),
        params: vec![],
    };
    let rows = json!({"ok": {"rows": [{"given_name": "Cy", "city": "Oslo", "name": "Mug"}]}});
    let cached = json!({"ok": {"value": "{\"billing_name\":\"Di\",\"city\":\"Oslo\"}"}});
    let get = Call::Cache {
        command: "GET".into(),
        args: vec![json!("person:1")],
    };
    let ok = json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}});
    let effects = vec![
        effect(0, form, ok),
        effect(1, insert, json!({"ok": {"rows": []}})),
        effect(2, select, rows),
        effect(3, get, cached),
    ];
    let input = http_input("POST", "/people", body);
    let redacted = redactor.redact(capture_with(input, effects, Value::Null));
    let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
    for raw in [
        "Ann Lee",
        "\"Lee\"",
        "12345",
        "1990-01-02",
        "=Al",
        "0150",
        "\"Bo\"",
        "Kirkeveien",
    ] {
        assert!(!text.contains(raw), "{raw} in {text}");
    }
    for raw in ["\"Cy\"", "Di\\\""] {
        assert!(!text.contains(raw), "{raw} in {text}");
    }
    for kept in [
        "\"city\":\"Oslo\"",
        "\"name\":\"Mug\"",
        "city=Oslo&name=redacted-",
        "\"Oslo\"]",
    ] {
        assert!(text.contains(kept), "{kept} not in {text}");
    }
}

mod bare_names;
mod default_masking;
