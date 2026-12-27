//! `reproit show`: the decoded rows of each database, and the limits.

use reproit_cli::project::Project;
use reproit_cli::show::view;
use reproit_engine::Redactor;
use reproit_proxy::{Backend, error_response};
use reproit_record::{Body, Call, Effect, PgStep, PgType, RedisValue, Reply};
use serde_json::{Value, json};

#[path = "../common/mod.rs"]
mod common;
use common::{mcp, reproit, text};
mod build;
use build::*;
mod disguised;
mod secrets;

#[tokio::test]
async fn one_command_shows_the_request_and_the_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // The app cannot run: `show` must not start it.
    assert!(reproit(dir, &[], &["init", "--", "/no/such/app"]).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let rows: &[&[Option<&str>]] = &[&[Some("7"), None, Some("$2b$CANARY")]];
    let wire = pg_rows(&["id", "coupon", "password_hash"], rows);
    let mut capture = capture(vec![
        pg("SELECT id, coupon, password_hash FROM carts WHERE id = $1", &["7"], &wire),
        redis(&["GET", "rate"], &bulk("two\nrows")),
    ]);
    capture.boot = vec![pg("SELECT 1", &[], &pg_rows(&["one"], &[&[Some("1")]]))];
    capture.request.method = "POST".to_owned();
    capture.request.headers = vec![("authorization".into(), "Bearer CANARY".into())];
    capture.request.body = Body::Text(r#"{"cart": 7, "password": "CANARY"}"#.to_owned());
    project.store.save(&capture).await.unwrap();
    let (id, key) = (capture.id.as_str(), capture.effects[0].key.to_string());

    let out = reproit(dir, &[], &["show", id]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let human = text(&out);
    assert!(!human.contains("CANARY"), "{human}");
    for want in [
        "request: POST /x",
        r#""cart":7"#,
        "calls: 3",
        "(startup)",
        &format!("2. {key}"),
        "sql: SELECT id, coupon, password_hash FROM carts WHERE id = $1",
        r#"params: ["7"]"#,
        r#"-> 1 rows, columns ["id","coupon","password_hash"]"#,
        r#"["7",null,"[REDACTED]"]"#,
        r#"-> "two\nrows""#,
    ] {
        assert!(human.contains(want), "no {want}: {human}");
    }
    let json = reproit(dir, &[], &["inspect", id, "--json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["calls"][1]["key"], key);
    assert_eq!(json["calls"][1]["reply"]["results"][0]["row_count"], 1);

    // The MCP tool gives the same view, and names what it is for.
    let call = |n: u8, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": n, "method": method, "params": params});
    let requests = [
        call(1, "tools/call", json!({"name": "show", "arguments": {"id": id}})),
        call(2, "tools/list", json!({})),
    ];
    let out = mcp(dir, &[], &requests);
    let replies: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let tool = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(tool).unwrap()["calls"], json["calls"]);
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let tool = tools.iter().find(|t| t["name"] == "show").unwrap();
    assert!(tool["description"].as_str().unwrap().contains("recorded rows"), "{tool}");

    // CI has only the kept check.
    project.write_check(&capture).unwrap();
    std::fs::remove_dir_all(dir.join(".reproit/captures")).unwrap();
    let kept = text(&reproit(dir, &[], &["show", id]));
    assert!(kept.contains("from the kept check") && !kept.contains("CANARY"), "{kept}");
    let missing = reproit(dir, &[], &["show", "f-1797166490009-00000001"]);
    assert_eq!(missing.status.code(), Some(2), "{}", text(&missing));
}

/// A login query names the password, and the rest of its row is what a person needs.
#[test]
fn a_secret_column_does_not_hide_the_others() {
    let sql = "SELECT api_tokens.id, email, password_hash FROM api_tokens WHERE email = $1";
    let wire =
        pg_rows(&["id", "email", "password_hash"], &[&[Some("7"), Some("a@b.c"), Some("x")]]);
    let view = shown(capture(vec![pg(sql, &["a@b.c"], &wire)]));
    let call = &view["calls"][0];
    assert_eq!(call["call"]["statements"][0]["params"], json!(["a@b.c"]));
    assert_eq!(call["reply"]["results"][0]["rows"], json!([["7", "a@b.c", "[REDACTED]"]]));
}

#[test]
fn postgres_binary_cells_and_later_runs_are_decoded() {
    let int = PgType::Int4;
    let types =
        [int, PgType::Numeric, PgType::Timestamptz, PgType::Bool, PgType::Jsonb, PgType::Float8];
    let names: Vec<String> = ["a", "b", "c", "d", "e", "f"].map(str::to_owned).to_vec();
    let numeric = [0, 2, 0, 0, 0x40, 0, 0, 2, 0, 12, 0x13, 0x88];
    let micros = (822_873_600_250_000_i64).to_be_bytes();
    let float = 1.5f64.to_be_bytes();
    let row: Vec<Option<&[u8]>> = vec![
        Some(&[0xFF, 0xFF, 0xFF, 0xFE]),
        Some(&numeric),
        Some(&micros),
        Some(&[1]),
        Some(b"\x01{\"n\": null}"),
        Some(&float),
    ];
    let tail = [Backend::data_row(&row), Backend::command_complete("SELECT 1")].concat();
    let want = json!([[-2, "-12.50", "2026-01-28 00:00:00.25+00", true, {"n": null}, 1.5]]);
    let portal = [Backend::typed_row_description(&names, &types, &[true]), tail.clone()].concat();
    assert_eq!(first_rows(pg("SELECT a", &[], &portal)), want);

    // A named statement is described once, and its description says nothing about the format.
    let mut capture = capture(vec![pg("SELECT  a", &[], &tail)]);
    let step = PgStep { sql: "SELECT a".to_owned(), ..PgStep::default() };
    let described =
        [Backend::parameter_description(&[]), Backend::typed_row_description(&names, &types, &[])];
    capture.support = vec![Effect::new(
        Call::Postgres { steps: vec![step] },
        Reply::Postgres { wire: Body::from_bytes(&described.concat()) },
    )];
    let view = shown(capture);
    assert_eq!(view["calls"][0]["reply"]["results"][0]["rows"], want, "{view}");
}

#[test]
fn mysql_rows_counts_and_errors_are_decoded() {
    let columns = [
        vec![4],
        mysql_column("id", "id", 0x03),
        mysql_column("at", "at", 0x0C),
        mysql_column("price", "price", 0xF6),
        mysql_column("note", "note", 0xFD),
        EOF.to_vec(),
    ];
    let binary =
        [&[0, 0b10_0000][..], &7i32.to_le_bytes(), &[7, 0xEA, 7, 1, 5, 10, 0, 1], &lenenc("12.50")]
            .concat();
    let text = [lenenc("7"), lenenc("2026-01-05 10:00:01"), lenenc("12.50"), vec![0xFB]].concat();
    for row in [binary, text] {
        let packets = [&columns[..], &[row, EOF.to_vec()]].concat();
        let want = json!([[7, "2026-01-05 10:00:01", "12.50", null]]);
        assert_eq!(first_rows(mysql("SELECT 1", &packets)), want);
    }
    let ok = reply(mysql("DELETE FROM a", &[vec![0, 3, 0, 2, 0, 0, 0]]));
    assert_eq!(ok["results"], json!([{"affected_rows": 3}]));
    let error = [&[0xFF, 0x7A, 4][..], b"#42S02Table 'shop.a' doesn't exist"].concat();
    let error = reply(mysql("SELECT 1", &[error]));
    assert_eq!(error["error"]["code"], "1146");
    assert_eq!(error["error"]["message"], "Table 'shop.a' doesn't exist");
}

#[test]
fn mssql_mongo_redis_and_errors_are_decoded() {
    let guid = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";
    let row = json!([[7, guid, "-12.50", "2026-01-05T10:00:01.25", "2026-01-05", true, null]]);
    let types = json!([
        "bigint",
        "uniqueidentifier",
        "decimal(10,2)",
        "datetime2",
        "date",
        "bit",
        "nvarchar"
    ]);
    let columns = json!(["a", "b", "c", "d", "e", "f", "g"]);
    let answer = json!({"columns": columns, "types": types, "rows": row});
    let mut want = row;
    want[0][3] = "2026-01-05 10:00:01.25".into();
    assert_eq!(first_rows(mssql("SELECT 1", &answer)), want);
    let refused =
        reply(mssql("SELECT 1", &json!({"error": {"number": 208, "message": "no table"}})));
    assert_eq!(
        (&refused["error"]["code"], &refused["error"]["message"]),
        (&json!("208"), &json!("no table"))
    );
    let found = bson::doc! {"cursor": {"firstBatch": [{"n": 1, "x": bson::Bson::Null}]}, "ok": 1.0};
    let found = reply(mongo(&bson::doc! {"find": "orders"}, &found));
    assert_eq!(found["document"]["cursor"]["firstBatch"], json!([{"n": 1, "x": null}]));
    assert_eq!(reply(redis(&["GET", "a"], &RedisValue::Null)), json!({"value": null}));
    let publish = Call::Nats {
        subject: "orders.new".to_owned(),
        headers: vec![],
        payload: Body::Text(r#"{"id":7,"token":"x"}"#.to_owned()),
        request: false,
    };
    let sent = Effect::new(publish, Reply::Nats { wire: Body::default() });
    let sent = shown(capture(vec![sent]))["calls"][0].clone();
    assert_eq!(sent["call"]["payload"], json!({"id": 7, "token": "[REDACTED]"}));
    assert_eq!(sent["reply"], Value::Null);
    let error = reply(pg("SELECT x", &[], &error_response("42703", "column \"x\" does not exist")));
    assert_eq!(error["error"]["message"], "column \"x\" does not exist");
}

#[test]
fn long_replies_are_cut_and_full_lifts_the_limit() {
    let row: &[Option<&str>] = &[Some("1")];
    let effect = pg("SELECT id FROM a", &[], &pg_rows(&["id"], &vec![row; 51]));
    let long = redis(&["GET", "page"], &bulk(&"é ".repeat(2_000)));
    let capture = capture([vec![effect; 200], vec![long]].concat());
    let redactor = Redactor::new(&[], &[]);
    let cut = view(capture.clone(), &redactor, false);
    let calls = cut["calls"].as_array().unwrap();
    assert_eq!((calls.len(), &cut["call_count"]), (200, &json!(201)));
    let result = &calls[0]["reply"]["results"][0];
    assert_eq!((result["rows"].as_array().unwrap().len(), &result["row_count"]), (50, &json!(51)));
    let full = view(capture, &redactor, true);
    assert_eq!(full["calls"][0]["reply"]["results"][0]["rows"].as_array().unwrap().len(), 51);
    assert_eq!(full["calls"][200]["reply"]["value"].as_str().unwrap().chars().count(), 4_000);
}
