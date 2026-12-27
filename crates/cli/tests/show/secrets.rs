//! The secrets that must not be in the view of a capture.

use reproit_proxy::{Backend, encode_msg, error_response};
use reproit_record::{Body, Effect, PgType, RedisValue, Reply};
use serde_json::json;

use crate::build::*;

/// Every place where a stored secret has no field name of its own. `keep` must stay readable.
#[test]
fn stored_secrets_do_not_reach_the_view() {
    let secret = Some("CANARY");
    let two = |a: &str, b: &str| pg_rows(&[a, b], &[&[Some("keep"), secret]]);
    let error = |detail: &str| {
        let body = [b"SERROR\0C23505\0Mkeep\0D", detail.as_bytes(), b"\0\0"].concat();
        encode_msg(b'E', &body)
    };
    let unnamed =
        [Backend::data_row(&[Some("keep"), secret]), Backend::command_complete("SELECT 1")]
            .concat();
    let session = "tok_0123456789abcdef";
    let long = "CANARYs3ss10nId0000";
    let cases = vec![
        ("name", pg("SELECT name, api_key FROM u", &[], &two("name", "api_key"))),
        ("star", pg("SELECT * FROM u", &[], &two("name", "PasswordHash"))),
        ("alias", pg("SELECT name, u.password AS p FROM u", &[], &two("name", "p"))),
        ("bare alias", pg("SELECT name, lower(u.password) p FROM u", &[], &two("name", "p"))),
        ("function", pg("SELECT name, md5(password) FROM u", &[], &two("name", "md5"))),
        (
            "alias in a subquery",
            pg(
                "WITH x AS (SELECT name, password AS p FROM u) SELECT name, p AS q FROM x",
                &[],
                &two("name", "q"),
            ),
        ),
        ("union", pg("SELECT 'keep' FROM t UNION SELECT password FROM u", &[], &two("name", "b"))),
        (
            "cte columns",
            pg("WITH keep(a) AS (SELECT password FROM u) SELECT a FROM keep", &[], &two("n", "a")),
        ),
        (
            "table columns",
            pg("SELECT a FROM (SELECT password FROM u) AS keep(a)", &[], &two("n", "a")),
        ),
        (
            "session id with no placeholder",
            pg("SELECT id FROM sessions WHERE keep = 1", &[], &pg_rows(&["id"], &[&[Some(long)]])),
        ),
        ("no name", pg("SELECT name, 'x' || password FROM u", &[], &two("name", "?column?"))),
        ("unnamed", pg("SELECT name, password FROM u", &[], &unnamed)),
        (
            "returning",
            pg(
                "INSERT INTO u (name) VALUES ('keep') RETURNING name, secret AS s",
                &[],
                &two("name", "s"),
            ),
        ),
        (
            "json column",
            pg(
                "SELECT name, d FROM u",
                &[],
                &pg_rows(&["name", "d"], &[&[Some("keep"), Some(r#"{"a":{"token":"CANARY"}}"#)]]),
            ),
        ),
        (
            "pattern",
            pg(
                "SELECT name, d FROM u",
                &[],
                &pg_rows(&["name", "d"], &[&[Some("keep"), Some("Bearer CANARY")]]),
            ),
        ),
        (
            "session id behind a placeholder",
            pg(
                "SELECT name, id FROM s WHERE id = $1",
                &[session],
                &pg_rows(&["name", "id"], &[&[Some("keep"), Some(long)]]),
            ),
        ),
        (
            "detail",
            pg(
                "INSERT INTO u (api_key) VALUES ($1)",
                &["CANARY"],
                &error("Key (api_key)=(CAN)ARY) already exists."),
            ),
        ),
        (
            "failing row",
            pg(
                "INSERT INTO u (name) VALUES ('keep')",
                &[],
                &error("Failing row contains (1, CANARY)."),
            ),
        ),
        ("literal", pg("UPDATE u SET password = 'CANARY' WHERE name = $1", &["x"], &error("keep"))),
        ("backslash", pg(r"UPDATE u SET n = 'a\'b', password = 'CANARY'", &[], &error("keep"))),
        ("number", pg("UPDATE u SET cvv = 90210 WHERE id = 1", &[], &error("keep"))),
    ];
    assert_masked(cases);
}

#[test]
fn stored_secrets_of_other_databases_do_not_reach_the_view() {
    let cases = vec![
        ("hget", redis(&["HGET", "keep", "password"], &bulk("CANARY"))),
        ("hset", redis(&["HSET", "keep", "password", "CANARY"], &RedisValue::Int(1))),
        ("key", redis(&["SET", "token:CANARY", "CANARY"], &RedisValue::Simple("keep".into()))),
        (
            "hgetall",
            redis(
                &["HGETALL", "u"],
                &RedisValue::Array(vec![bulk("keep"), bulk("1"), bulk("password"), bulk("CANARY")]),
            ),
        ),
        ("redis json", redis(&["GET", "keep"], &bulk(r#"{"password":"CANARY"}"#))),
        (
            "mysql alias",
            mysql(
                "SELECT name, password p FROM u",
                &[
                    vec![2],
                    mysql_column("name", "name", 0xFD),
                    mysql_column("p", "password", 0xFD),
                    EOF.to_vec(),
                    [lenenc("keep"), lenenc("CANARY")].concat(),
                    EOF.to_vec(),
                ],
            ),
        ),
        (
            "mysql literal and error",
            mysql(
                r#"INSERT INTO keep (api_key) VALUES ("CANARY")"#,
                &[[&[0xFF, 0x26, 4][..], b"#23000Duplicate entry 'CAN'ARY' for key 'u.api_key'"]
                    .concat()],
            ),
        ),
        (
            "mssql alias",
            mssql(
                "SELECT [name], [Password] AS [p] FROM [u]",
                &json!({"columns": ["name", "p"], "rows": [["keep", "CANARY"]]}),
            ),
        ),
        (
            "mongo field and alias",
            mongo(
                &bson::doc! {"aggregate": "keep", "pipeline": [{"$project": {"p": "$user.password"}}]},
                &bson::doc! {"cursor": {"firstBatch": [{"p": "CANARY", "user": {"password": "CANARY"}}]}},
            ),
        ),
    ];
    assert_masked(cases);
}

pub fn assert_masked(cases: Vec<(&str, Effect)>) {
    for (name, effect) in cases {
        let view = shown(capture(vec![effect])).to_string();
        assert!(
            !view.contains("CAN") && !view.contains("ARY") && !view.contains("90210"),
            "{name}: {view}"
        );
        assert!(view.contains("[REDACTED]"), "{name}: {view}");
        assert!(
            view.contains("keep") || ["backslash", "number", "key"].contains(&name),
            "{name}: {view}"
        );
        assert!(!view.contains("undecoded"), "{name}: {view}");
    }
}

/// The name of the secret is in a JSON key, or after the `FROM` of a function call.
#[test]
fn a_secret_that_only_an_expression_names_does_not_reach_the_view() {
    let two = |a: &str, b: &str| pg_rows(&[a, b], &[&[Some("keep"), Some("CANARY")]]);
    assert_masked(vec![
        ("json key", pg("SELECT name, d->>'password' AS x FROM u", &[], &two("name", "x"))),
        ("json path", pg("SELECT name, d #>> '{a,password}' x FROM u", &[], &two("name", "x"))),
        (
            "json function",
            pg("SELECT name, json_extract(d, '$.a.password') x FROM u", &[], &two("name", "x")),
        ),
        (
            "json key with no alias",
            pg("SELECT name, d->'cvv' FROM u", &[], &two("name", "?column?")),
        ),
        ("json filter", pg("SELECT 1 FROM keep WHERE d->>'password' = 'CANARY'", &[], b"")),
        ("trim", pg("SELECT name, trim(BOTH FROM password) AS x FROM u", &[], &two("name", "x"))),
        (
            "substring",
            pg("SELECT name, substring(password FROM 1) AS x FROM u", &[], &two("name", "x")),
        ),
    ]);
    let sql = "SELECT d->>'name' AS x FROM u WHERE id = $1";
    let rows = first_rows(pg(sql, &["7"], &pg_rows(&["x"], &[&[Some("ada")]])));
    assert_eq!(rows, json!([["ada"]]));
}

/// A number is a secret under each name that hides a text, unless the name counts tokens.
#[test]
fn numbers_under_a_secret_name_are_masked() {
    let names = ["user_pwd", "secret_code", "token_count"].map(str::to_owned);
    let row = [4321, 8765, 12_i32].map(i32::to_be_bytes);
    let row: Vec<Option<&[u8]>> = row.iter().map(|cell| Some(&cell[..])).collect();
    let wire = [
        Backend::typed_row_description(&names, &[PgType::Int4; 3], &[true]),
        Backend::data_row(&row),
        Backend::command_complete("SELECT 1"),
    ];
    let rows = first_rows(pg("SELECT * FROM accounts", &[], &wire.concat()));
    assert_eq!(rows, json!([["[REDACTED]", "[REDACTED]", 12]]));
    let json = pg_rows(&["d"], &[&[Some(r#"{"user_pwd":4321,"token_count":12}"#)]]);
    let rows = first_rows(pg("SELECT d FROM accounts", &[], &json));
    assert_eq!(rows, json!([[r#"{"token_count":12,"user_pwd":"[REDACTED]"}"#]]));
}

/// Postgres quotes a value and a name in the same way. Only the name stays.
#[test]
fn values_in_double_quotes_leave_the_error_of_a_secret_statement() {
    let message = |sql: &str, text: &str| {
        reply(pg(sql, &["x"], &error_response("22P02", text)))["error"]["message"].clone()
    };
    let secret = "SELECT id FROM u WHERE api_key = $1";
    for (text, want) in [
        (r#"invalid input syntax for type uuid: "CANARY""#, r#"type uuid: "[REDACTED]""#),
        (r#"invalid input for type uuid: "CAN"A'R(Y""#, r#"type uuid: "[REDACTED]""#),
        (r#"value "90210" is out of range for type integer"#, r#"value "[REDACTED]" is out"#),
        (r#"violates unique constraint "u_api_key_key""#, r#"constraint "u_api_key_key""#),
        (r#"null value in column "a" of relation "u": "CANARY""#, r#"relation "u": "[REDACTED]""#),
        (r#"unterminated "CANARY"#, r#"unterminated "[REDACTED]"#),
    ] {
        let got = message(secret, text);
        let got = got.as_str().unwrap();
        assert!(got.contains(want), "{got}");
        assert!(!got.contains("CAN") && !got.contains('Y') && !got.contains("90210"), "{got}");
    }
    let plain = r#"invalid input syntax for type uuid: "x""#;
    assert_eq!(message("SELECT id FROM u WHERE id = $1", plain), plain);
}

/// `[redact] inbound = false` stores the request exact. The view still masks it, also where the
/// app used the secret later. A MongoDB call never has a placeholder.
#[test]
fn an_inbound_secret_is_masked_wherever_the_app_used_it() {
    let sid = "CANARYs3ss10nId0000";
    let row = pg_rows(&["id", "user_id"], &[&[Some(sid), Some("42")]]);
    let mut capture = capture(vec![
        pg("SELECT id, user_id FROM sessions WHERE id = $1", &[sid], &row),
        mongo(
            &bson::doc! {"find": "sessions", "filter": {"sid": sid}},
            &bson::doc! {"cursor": {"firstBatch": [{"sid": sid, "n": 42}]}},
        ),
    ]);
    capture.request.headers = vec![("cookie".into(), format!("sid={sid}"))];
    let keys = capture.effects.iter().map(|e| e.key.to_string()).collect::<Vec<_>>();
    let view = shown(capture);
    assert!(!view.to_string().contains("CANARY"), "{view}");
    assert_eq!(view["calls"][0]["reply"]["results"][0]["rows"][0][1], "42");
    assert_eq!(view["calls"][1]["reply"]["document"]["cursor"]["firstBatch"][0]["n"], 42);
    // The keys are those that `--answer` takes.
    assert_eq!(view["calls"][0]["key"], keys[0]);
}

/// `verify_auth` claims have the rules of rows and bodies, and the IDs of a session or a token are
/// secrets too. The subject and the roles stay, because they say whose request it was.
#[test]
fn a_secret_in_the_auth_claims_does_not_reach_the_view() {
    let mut capture = capture(vec![]);
    capture.recorded_at_ms = 1_797_166_490_009;
    capture.request.headers = vec![("authorization".into(), "Bearer CANARYs3ss10nId0000".into())];
    capture.ticks = serde_json::from_value(json!({
        "clock": [1_797_166_489_250.5, 1.0],
        "auth": [
            {"sub": "keep-user", "roles": ["keep-admin"], "exp": 1_797_170_000, "jti": "CANARY-jti",
             "sid": "CANARY-sid", "nonce": "CANARY-nonce", "access_token": "CANARY-token",
             "act": {"password": "CANARY-act", "api_key": "CANARY-key"},
             "session": "CANARYs3ss10nId0000", "note": "Bearer CANARYabcdefgh",
             "meta": r#"{"client_secret":"CANARY-json","plan":"keep-plan"}"#},
            null,
        ],
        "values": {"flag": ["keep-flag"], "reproit:random/8": ["CANARY0011223344"]},
    }))
    .unwrap();
    let view = shown(capture);
    let text = reproit_cli::show::render(&view);
    for shown in [view.to_string(), text.clone()] {
        assert!(!shown.contains("CANARY") && !shown.contains("reproit:random"), "{shown}");
        for keep in ["keep-user", "keep-admin", "keep-plan", "keep-flag", "1797170000"] {
            assert!(shown.contains(keep), "{keep}: {shown}");
        }
    }
    assert_eq!(view["verify_auth"][0]["jti"], "[REDACTED]");
    assert_eq!(view["verify_auth"][1], json!(null));
    assert!(text.contains("\nverify_auth: [{"), "{text}");
    assert!(text.contains("\nrecorded at: 2026-12-13T12:54:50.009Z\n"), "{text}");
    assert!(text.contains("\nclock: 2026-12-13T12:54:49.250Z\n"), "{text}");
    // A clock that no date can hold gives no line, and no panic.
    let mut capture = crate::common::failed_capture(1, None);
    capture.ticks.clock = vec![1e300];
    let text = reproit_cli::show::render(&shown(capture));
    assert!(text.contains("recorded at: 1970-01-01T00:00:00.001Z") && !text.contains("clock:"));
}

/// `SELECT u FROM users u` gives the whole row as one value, with no field names.
#[test]
fn a_whole_row_value_gives_only_its_size() {
    let text = b"(7,CANARY)".to_vec();
    let binary = [&[0, 0, 0, 1, 0, 0, 0, 25, 0, 0, 0, 6][..], b"CANARY"].concat();
    for cell in [text, binary] {
        let mut wire = Backend::typed_row_description(&["u".to_owned()], &[], &[]);
        // The description ends with the type OID (4), length (2), modifier (4), and format (2).
        let at = wire.len() - 12;
        wire[at..at + 4].copy_from_slice(&16_385u32.to_be_bytes());
        wire.extend(Backend::data_row(&[Some(&cell[..])]));
        wire.extend(Backend::command_complete("SELECT 1"));
        let rows = first_rows(pg("SELECT u FROM users u", &[], &wire));
        assert_eq!(rows, json!([[format!("<composite value, {} bytes>", cell.len())]]));
    }
}

/// A reply that is cut or changed gives a size, never a panic or its bytes.
#[test]
fn damaged_replies_give_no_bytes() {
    let good = [
        pg("SELECT password FROM u", &[], &pg_rows(&["password"], &[&[Some("CANARY")]])),
        mssql("SELECT password FROM u", &json!({"columns": ["password"], "rows": [["CANARY"]]})),
        mysql(
            "SELECT password FROM u",
            &[
                vec![1],
                mysql_column("password", "password", 0xFD),
                EOF.to_vec(),
                lenenc("CANARY"),
                EOF.to_vec(),
            ],
        ),
        redis(&["HGET", "u", "password"], &bulk("CANARY")),
        mongo(&bson::doc! {"find": "u"}, &bson::doc! {"password": "CANARY"}),
    ];
    for effect in good {
        let (Reply::Postgres { wire }
        | Reply::Mssql { wire }
        | Reply::Mysql { wire }
        | Reply::Redis { wire }
        | Reply::Mongo { wire }) = &effect.reply
        else {
            unreachable!()
        };
        let bytes = wire.to_bytes().unwrap();
        for at in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[at] ^= 0xFF;
            // A changed name is a name that no rule knows, so only the cut replies must be clean.
            for (cut, wire) in [(true, &bytes[..at]), (false, &flipped[..])] {
                let wire = Body::from_bytes(wire);
                let reply = match &effect.reply {
                    Reply::Postgres { .. } => Reply::Postgres { wire },
                    Reply::Mssql { .. } => Reply::Mssql { wire },
                    Reply::Mysql { .. } => Reply::Mysql { wire },
                    Reply::Redis { .. } => Reply::Redis { wire },
                    _ => Reply::Mongo { wire },
                };
                let view = shown(capture(vec![Effect::new(effect.call.clone(), reply)]));
                assert!(!cut || !view.to_string().contains("CANARY"), "{at}: {view}");
            }
        }
    }
}
