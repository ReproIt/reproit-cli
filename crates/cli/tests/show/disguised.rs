//! Fixed inputs for the leaks that `fuzz_show_bugreport` found: secrets behind an escape, in hex,
//! in an expression, or as an echo.

use reproit_record::{Capture, Effect, ErrorIdentity};
use serde_json::json;

use crate::build::*;
use crate::secrets::assert_masked;

/// Built at run time, so that no whole key shape is in the source.
fn token() -> String {
    token_of("CANARY0123456789")
}

fn token_of(text: &str) -> String {
    ["sk", "live", text].join("_")
}

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().concat()
}

fn rows(sql: &str, columns: &[&str], cells: &[Option<&str>]) -> Effect {
    pg(sql, &[], &pg_rows(columns, &[cells]))
}

fn assert_gone(capture: Capture) -> serde_json::Value {
    let view = shown(capture);
    let text = reproit_cli::show::render(&view);
    for shown in [view.to_string(), text] {
        assert!(!shown.contains("CAN") && !shown.contains(&hex("CAN")), "{shown}");
    }
    view
}

#[test]
fn the_name_and_the_error_of_a_capture_are_masked() {
    let mut capture = capture(vec![]);
    // Each text has its own token, because an echo would be masked by another rule.
    capture.name = Some(token_of("CANNED0123"));
    capture.outcome.error = Some(ErrorIdentity {
        kind: token_of("CANCEL0123"),
        message: format!("a\\n{} \\x{}", token(), hex(&token())),
        frame: Some(format!("a\x1b[31m{}", token())),
    });
    let view = assert_gone(capture);
    let message = view["outcome"]["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("a\\ntok_"), "{message}");
}

#[test]
fn a_disguised_column_is_masked() {
    let two = |sql: &str, name: &str| rows(sql, &["a", name], &[Some("keep"), Some("CANARY")]);
    let answer = json!({"columns": ["a", "p"], "rows": [["keep", "CANARY"]]});
    let mysql_row = |sql: &str, name: &str, value: &str, kind: u8| {
        let cells = [lenenc("keep"), lenenc(value)].concat();
        let columns = [mysql_column("a", "a", 0xFD), mysql_column(name, "", kind)];
        let [a, b] = columns;
        mysql(sql, &[vec![2], a, b, EOF.to_vec(), cells, EOF.to_vec()])
    };
    let bytes = format!("\\x{}", hex(&token()));
    assert_masked(vec![
        ("pin", two("SELECT a, login_pin FROM u", "login_pin")),
        ("star", two("SELECT *, trim(BOTH FROM password) FROM u", "btrim")),
        ("case", two("SELECT *, CASE WHEN true THEN password END FROM u", "case")),
        ("cast", two("SELECT *, CAST(lower(password) AS text) FROM u", "lower")),
        ("literal alias", mysql_row("SELECT *, password AS 'p' FROM u", "p", "CANARY", 0xFD)),
        (
            "expression name",
            mysql_row(
                "SELECT *, token_count + password FROM u",
                "token_count + password",
                "90210",
                3,
            ),
        ),
        // MySQL reads `--1` as two minus signs, so the rest of the line is SQL.
        (
            "two minus signs",
            mysql_row("SELECT *, 5--1 + password AS p FROM u", "p", "CANARY", 0xFD),
        ),
        // In Postgres `[` starts no name.
        ("array", two("SELECT *, (ARRAY['a]', password])[2] AS p FROM u", "p")),
        ("mssql alias", mssql("SELECT *, p = password FROM u", &answer)),
        (
            "object key",
            mongo(
                &bson::doc! {"find": "keep"},
                &bson::doc! {"cursor": {"firstBatch": [{ token(): 1 }]}},
            ),
        ),
        ("bytea", rows("SELECT a, d FROM u", &["a", "d"], &[Some("keep"), Some(&bytes)])),
    ]);
}

#[test]
fn a_disguised_literal_is_masked() {
    let mysql_error = |sql: &str, text: &str| {
        mysql(sql, &[[&[0xFF, 0x26, 4][..], b"#22007", text.as_bytes()].concat()])
    };
    let pg_error = |text: &str| reproit_proxy::error_response("22P02", text);
    assert_masked(vec![
        ("identified", pg("ALTER USER keep IDENTIFIED BY 'CANARY'", &[], b"")),
        // A pattern that ran before the SQL rules took the start of the literal only.
        ("dollar", pg("UPDATE keep SET password = $a$CAN&I\":fARY$a$", &[], b"")),
        (
            "json literal",
            pg(
                r#"SELECT 1 FROM keep WHERE d @> '{"api_key": "CANARY"}'"#,
                &[],
                &pg_error(r#"invalid input syntax for type uuid: "CANARY""#),
            ),
        ),
        ("redis key", redis(&["MGET", "keep", "user_pwd:CANARY"], &bulk("x"))),
        (
            "mongo numbers",
            mongo(
                &bson::doc! {"find": "keep", "filter": {"user_pwd": {"$in": [90210]}}},
                &bson::doc! {"cursor": {"firstBatch": [{"login_pin": 90210}]}},
            ),
        ),
        (
            "mongo expression",
            mongo(
                &bson::doc! {"find": "keep", "filter": {"$expr": {"$eq": ["$password", "CANARY"]}}},
                &bson::doc! {"ok": 1},
            ),
        ),
    ]);
    let text = "Incorrect integer value: 'CAN'ARY' for column 'n' at row 1";
    let error = &reply(mysql_error("UPDATE u SET password = 'x'", text))["error"]["message"];
    assert_eq!(*error, "Incorrect integer value: '[REDACTED]' for column '[REDACTED]' at row 1");
    let bytes =
        bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: token().into_bytes() };
    let found = bson::doc! {"cursor": {"firstBatch": [{"d": bytes}]}};
    let view = assert_gone(capture(vec![mongo(&bson::doc! {"find": "u"}, &found)]));
    assert!(view.to_string().contains("[REDACTED]"), "{view}");
}

#[test]
fn a_kept_answer_is_masked_like_the_reply() {
    let mut effects = vec![
        rows("SELECT a, password AS p FROM u", &["a", "p"], &[Some("keep"), None]),
        redis(&["HGET", "u", "password"], &bulk("x")),
    ];
    let view = [vec![1], mysql_column("v0", "password", 0xFD), EOF.to_vec(), EOF.to_vec()];
    effects.push(mysql("SELECT * FROM v", &view));
    let mut capture = capture(effects);
    let keys: Vec<_> = capture.effects.iter().map(|effect| effect.key.clone()).collect();
    let [sql, hget, from_view] = keys.try_into().unwrap();
    capture.answers.insert(sql, json!({"columns": ["a", "p"], "rows": [["keep", "CANARY"]]}));
    capture.answers.insert(hget, json!("CANARY"));
    capture.answers.insert(from_view, json!({"columns": ["v0"], "rows": [["CANARY"]]}));
    let view = assert_gone(capture);
    assert!(view.to_string().contains("keep"), "{view}");
}

/// A secret that one call names is known in the other calls and in the error too.
#[test]
fn an_echo_of_a_stored_secret_is_masked() {
    let secret = "CANARY / 01234";
    let mut capture = capture(vec![
        rows("SELECT note FROM t", &["note"], &[Some("was CANARY / 01234.")]),
        rows("SELECT password FROM u", &["password"], &[Some(secret)]),
        redis(&["GET", "a:CANARY%20%2F%2001234"], &bulk("keep")),
    ]);
    let message = format!("no user for {secret}");
    capture.outcome.error = Some(ErrorIdentity { kind: "E".into(), message, frame: None });
    let view = assert_gone(capture);
    let shown = &view["calls"][0]["reply"]["results"][0]["rows"][0][0];
    assert_eq!(*shown, "was [REDACTED].", "{view}");
}
