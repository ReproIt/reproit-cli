use reproit_record::{
    Answer, Body, Call, Fault, PgStep, PgType, Protocol, RedisValue, answer_template, call_template,
};
use serde_json::json;

#[test]
fn answers_parse_per_protocol() {
    let cases = [
        (
            Protocol::Http,
            json!({"status": 201, "headers": {"a": "b"}, "body": {"ok": true}}),
            Answer::Http {
                status: 201,
                headers: vec![("a".to_owned(), "b".to_owned())],
                body: Body::Text("{\"ok\":true}".to_owned()),
                trailers: vec![],
            },
        ),
        (
            Protocol::Postgres,
            json!({"columns": ["id", "p"], "rows": [[1, null], [true, "x"]], "types": ["text", null]}),
            Answer::Rows {
                columns: vec!["id".to_owned(), "p".to_owned()],
                types: vec![PgType::Text, PgType::Text],
                rows: vec![
                    vec![Some("1".to_owned()), None],
                    vec![Some("t".to_owned()), Some("x".to_owned())],
                ],
                command: "SELECT 2".to_owned(),
            },
        ),
        (
            Protocol::Postgres,
            json!({"error": {"code": "23505", "message": "dup"}}),
            Answer::PgError { code: "23505".to_owned(), message: "dup".to_owned() },
        ),
        (
            Protocol::Redis,
            json!(["a", 2, null, {"status": "OK"}, {"error": "ERR x"}]),
            Answer::Redis(RedisValue::Array(vec![
                RedisValue::Bulk(b"a".to_vec()),
                RedisValue::Int(2),
                RedisValue::Null,
                RedisValue::Simple("OK".to_owned()),
                RedisValue::Error("ERR x".to_owned()),
            ])),
        ),
    ];
    for (protocol, value, expected) in cases {
        assert_eq!(Answer::parse(protocol, &value).unwrap(), expected);
    }
    let bad = [
        (Protocol::Http, json!({"status": 700})),
        (Protocol::Postgres, json!({"columns": ["a"], "rows": [[1, 2]]})),
        (Protocol::Redis, json!({"other": 1})),
    ];
    for (protocol, value) in bad {
        assert!(Answer::parse(protocol, &value).is_err(), "{value}");
    }
}

/// Postgres column types come from the values, widen integers, and fall back to text for a
/// column of only nulls. `"types"` sets a column, and bad names and mixes are refused.
#[test]
fn pg_answer_types_are_inferred_or_set() {
    use PgType::{Bool, Float8, Int4, Int8, Jsonb, Text};
    let columns = ["i", "big", "f", "mix", "b", "s", "j", "none", "set"];
    let rows = json!([
        [2900, 5_000_000_000_i64, 0.25, 1, true, "a", {"k": [1]}, null, null],
        [null, 1, null, 1.5, false, null, [2], null, 7],
    ]);
    let value = json!({"columns": columns, "rows": rows,
        "types": [null, null, null, null, null, null, null, null, "int8"]});
    let Answer::Rows { types, rows, .. } = Answer::parse(Protocol::Postgres, &value).unwrap()
    else {
        panic!("not rows")
    };
    assert_eq!(types, [Int4, Int8, Float8, Float8, Bool, Text, Jsonb, Text, Int8]);
    let text = |row: &[Option<String>]| -> Vec<String> {
        row.iter().map(|c| c.clone().unwrap_or_else(|| "NULL".into())).collect()
    };
    let want = ["2900", "5000000000", "0.25", "1", "t", "a", r#"{"k":[1]}"#, "NULL", "NULL"];
    assert_eq!(text(&rows[0]), want);
    let want = ["NULL", "1", "NULL", "1.5", "f", "NULL", "[2]", "NULL", "7"];
    assert_eq!(text(&rows[1]), want);
    let one = |types: serde_json::Value, row: serde_json::Value| {
        let value = json!({"columns": ["a"], "rows": [row], "types": types});
        Answer::parse(Protocol::Postgres, &value).map_err(|e| e.to_string())
    };
    let Ok(Answer::Rows { types, .. }) = one(json!(["jsonb"]), json!([null])) else { panic!() };
    assert_eq!(types, [Jsonb]);
    let names = "use one of int4, int8, float8, bool, text, jsonb, numeric, timestamptz, \
        timestamp, or null";
    for (types, row, want) in [
        (json!(["integer"]), json!([1]), names),
        (json!([1]), json!([1]), names),
        (json!([]), json!([1]), "one entry per column (1)"),
        (json!(["int4"]), json!([5_000_000_000_i64]), "does not fit int4"),
        (json!(["bool"]), json!([1]), "does not fit bool"),
        (json!([null]), json!([u64::MAX]), "does not fit int8"),
        (json!(["numeric"]), json!(["1e5"]), "does not fit numeric"),
        (json!(["numeric"]), json!(["."]), "does not fit numeric"),
        (json!(["timestamptz"]), json!(["2026-02-30T00:00:00Z"]), "does not fit timestamptz"),
        (json!(["timestamptz"]), json!(["2026-01-05T10:00:00"]), "does not fit timestamptz"),
        (json!(["timestamptz"]), json!([1_767_600_000]), "does not fit timestamptz"),
    ] {
        let err = one(types, row).unwrap_err();
        assert!(err.contains(want), "{err}");
    }
    let mixed = json!({"columns": ["a"], "rows": [[1], ["x"]]});
    let err = Answer::parse(Protocol::Postgres, &mixed).unwrap_err().to_string();
    assert!(err.contains(r#"column "a" mixes int4 and text, set it in "types""#), "{err}");
    let typo = json!({"columns": ["a"], "rows": [], "type": ["int4"]});
    let err = Answer::parse(Protocol::Postgres, &typo).unwrap_err().to_string();
    assert!(err.contains(r#""type" is not a key, use columns, rows, command, types, error"#));
}

/// `numeric` and `timestamptz` come only from `"types"`. Cells hold the text that Postgres sends
/// with `TimeZone` UTC, and the binary microseconds match Postgres `timestamptz_send`.
#[test]
fn pg_answer_numeric_and_timestamptz() {
    let value = json!({"columns": ["price", "at"], "types": ["numeric", "timestamptz"], "rows": [
        ["12.50", "2026-01-05T10:00:00.25+02:00"],
        [3, "2024-02-29 00:00:00.000001Z"],
        ["-0.0001", "1999-12-31T23:59:59+00:00"],
        ["NaN", null],
    ]});
    let Answer::Rows { types, rows, .. } = Answer::parse(Protocol::Postgres, &value).unwrap()
    else {
        panic!("not rows")
    };
    assert_eq!(types, [PgType::Numeric, PgType::Timestamptz]);
    let cells: Vec<Vec<Option<&str>>> =
        rows.iter().map(|r| r.iter().map(Option::as_deref).collect()).collect();
    assert_eq!(
        cells,
        [
            [Some("12.50"), Some("2026-01-05 08:00:00.25+00")],
            [Some("3"), Some("2024-02-29 00:00:00.000001+00")],
            [Some("-0.0001"), Some("1999-12-31 23:59:59+00")],
            [Some("NaN"), None],
        ]
    );
    // `select encode(timestamptz_send('...'::timestamptz), 'hex')` on Postgres 17.
    let micros = reproit_record::timestamptz_micros;
    assert_eq!(micros("2026-01-05T10:00:00.25+02:00"), Some(0x0002_ea9e_36e6_d090));
    assert_eq!(micros("1999-12-31 23:59:59Z"), Some(-1_000_000));
    // Replay encodes a binary cell from the stored text, which has the Postgres `+00` offset.
    assert_eq!(micros("2026-01-05 08:00:00.25+00"), Some(0x0002_ea9e_36e6_d090));
    assert_eq!(micros("2026-01-05T10:00:00.1234567Z"), None);
}

/// A `timestamp` column has no offset. `sqlx` refuses a `timestamptz` for a `NaiveDateTime`.
#[test]
fn pg_answer_timestamp_without_time_zone() {
    let parse = |at: &str| {
        let value = json!({"columns": ["at"], "types": ["timestamp"], "rows": [[at]]});
        Answer::parse(Protocol::Postgres, &value).map_err(|err| err.to_string())
    };
    for (at, want) in [
        ("2026-01-05T10:00:00.25", "2026-01-05 10:00:00.25"),
        ("2026-01-05 10:00:00", "2026-01-05 10:00:00"),
    ] {
        let Ok(Answer::Rows { types, rows, .. }) = parse(at) else { panic!("{at}") };
        assert_eq!((types, rows), (vec![PgType::Timestamp], vec![vec![Some(want.to_owned())]]));
    }
    for at in ["2026-01-05T10:00:00Z", "2026-01-05 10:00:00+00", "2026-01-05T10:00:00+02:00", "x"] {
        let err = parse(at).unwrap_err();
        assert!(err.contains("does not fit timestamp"), "{at}: {err}");
    }
}

/// A Redis object answer that is not `{"status"}` or `{"error"}` names both keys and the plain
/// JSON shapes, so an integer reply is easy to find.
#[test]
fn redis_answer_error_lists_the_keys() {
    for value in [
        json!({"integer": 1}),
        json!({"status": 1}),
        json!({"status": "OK", "error": "x"}),
        json!({"status": "OK", "note": "x"}),
    ] {
        let err = Answer::parse(Protocol::Redis, &value).unwrap_err().to_string();
        for part in [r#""status""#, r#""error""#, "an integer such as 1 for INCR"] {
            assert!(err.contains(part), "{err}");
        }
    }
    assert_eq!(Answer::parse(Protocol::Redis, &json!(3)), Ok(Answer::Redis(RedisValue::Int(3))));
}

#[test]
fn fault_answers_parse_for_every_protocol_and_reject_bad_shapes() {
    for protocol in Protocol::ALL {
        let parse = |v: serde_json::Value| Answer::parse(protocol, &v);
        let refused = parse(json!({"error": "connection_refused"})).unwrap();
        assert_eq!(refused, Answer::Fault { protocol, fault: Fault::ConnectionRefused });
        let timeout = parse(json!({"error": "timeout"})).unwrap();
        assert_eq!(timeout, Answer::Fault { protocol, fault: Fault::Timeout { after_ms: 0 } });
        let slow = parse(json!({"error": "timeout", "after_ms": 60_000})).unwrap();
        assert_eq!(slow, Answer::Fault { protocol, fault: Fault::Timeout { after_ms: 60_000 } });
        for bad in [
            json!({"error": "timeout", "after_ms": 60_001}),
            json!({"error": "timeout", "after_ms": 1.5}),
            json!({"error": "timeout", "after_ms": "5"}),
            json!({"error": "timeout", "after_ms": -1}),
            json!({"error": "timeout", "status": 200}),
            json!({"error": "connection_refused", "after_ms": 5}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{protocol:?} {bad}");
        }
    }
    assert!(Answer::parse(Protocol::Http, &json!({"error": "boom"})).is_err());
}

#[test]
fn error_message_answers_become_protocol_errors() {
    let parse = |protocol| Answer::parse(protocol, &json!({"error": "disk on fire"})).unwrap();
    let message = "disk on fire".to_owned();
    let pg = Answer::PgError { code: "XX000".to_owned(), message: message.clone() };
    assert_eq!(parse(Protocol::Postgres), pg);
    let mysql = Answer::MysqlError { code: 1105, message: message.clone() };
    assert_eq!(parse(Protocol::Mysql), mysql);
    assert_eq!(parse(Protocol::Redis), Answer::Redis(RedisValue::Error(message)));
    let Answer::Mongo(doc) = parse(Protocol::Mongo) else { panic!("not a mongo answer") };
    assert_eq!(json!(doc), json!({"ok": 0, "errmsg": "disk on fire", "code": 1}));
}

/// Every protocol has a read and a write template, and each is a valid answer for it.
#[test]
fn answer_templates_parse_for_their_protocol() {
    for (protocol, write) in Protocol::ALL.into_iter().flat_map(|p| [(p, false), (p, true)]) {
        let template = reproit_record::answer_template(protocol, write);
        let value: serde_json::Value = serde_json::from_str(template).unwrap();
        Answer::parse(protocol, &value).unwrap_or_else(|e| panic!("{protocol:?}: {e}"));
        assert!(!template.contains('\''), "{protocol:?} template must be shell-safe");
    }
}

/// An app reads the first row of a `RETURNING` clause, so a reply without rows would fail it.
#[test]
fn postgres_writes_with_returning_get_a_template_with_rows() {
    let rowless = answer_template(Protocol::Postgres, true);
    let select = answer_template(Protocol::Postgres, false);
    let rows =
        |command: &str| format!(r#"{{"columns":["id"],"rows":[[1]],"command":"{command}"}}"#);
    let cases = [
        ("INSERT INTO t (a) VALUES ($1)", rowless.to_owned()),
        ("INSERT INTO t (a) VALUES ($1) RETURNING id", rows("INSERT 0 1")),
        (
            "insert into t (a) values ($1)\n on conflict do update set a = 1 returning(id)",
            rows("INSERT 0 1"),
        ),
        ("UPDATE t SET a = $1 WHERE id = $2 RETURNING *", rows("UPDATE 1")),
        ("DELETE FROM t WHERE id = $1 Returning id", rows("DELETE 1")),
        ("UPDATE t SET a = $1", rowless.to_owned()),
        // The word in a literal, a quoted name, a comment, or a longer name is no clause.
        ("INSERT INTO t (a) VALUES ('it''s returning') -- returning", rowless.to_owned()),
        ("UPDATE \"returning\" SET not_returning = 1 /* returning */", rowless.to_owned()),
        // The rows come from the main statement, not from the write in its `WITH` list.
        ("WITH x AS (DELETE FROM t RETURNING id) SELECT id FROM x", select.to_owned()),
        (
            "WITH x AS (DELETE FROM t RETURNING id) INSERT INTO u SELECT id FROM x",
            rowless.to_owned(),
        ),
        ("WITH x AS (SELECT 1) INSERT INTO u SELECT * FROM x RETURNING id", rows("INSERT 0 1")),
        ("SELECT id FROM t FOR UPDATE", select.to_owned()),
        ("INSERT INTO t VALUES ('\u{e9} open", rowless.to_owned()),
    ];
    for (sql, want) in cases {
        // Parse is a step of its own, and it runs nothing.
        let step = |execute| PgStep { sql: sql.to_owned(), execute, ..PgStep::default() };
        let got = call_template(&Call::Postgres { steps: vec![step(false), step(true)] });
        assert_eq!(got, want, "{sql}");
        Answer::parse(Protocol::Postgres, &serde_json::from_str(got).unwrap()).unwrap();
    }
}

#[test]
fn http_trailers_parse_and_bad_ones_are_refused_at_the_boundary() {
    let parse = |v: serde_json::Value| Answer::parse(Protocol::Http, &v);
    let Answer::Http { trailers, .. } = parse(
        json!({"status": 200, "trailers": {"Grpc-Status": "5", "grpc-message": "not found"}}),
    )
    .unwrap() else {
        panic!("not http")
    };
    let mut trailers = trailers;
    trailers.sort();
    assert_eq!(
        trailers,
        [
            ("grpc-message".to_owned(), "not found".to_owned()),
            ("grpc-status".to_owned(), "5".to_owned())
        ]
    );
    let Answer::Http { trailers, .. } = parse(json!({"status": 200})).unwrap() else {
        panic!("not http")
    };
    assert!(trailers.is_empty(), "no key, no trailers");
    let too_many: serde_json::Map<_, _> = (0..65).map(|i| (format!("x-{i}"), json!("v"))).collect();
    let at_limit: serde_json::Map<_, _> =
        too_many.iter().take(64).map(|(k, v)| (k.clone(), v.clone())).collect();
    parse(json!({"status": 200, "trailers": at_limit})).unwrap();
    let bad = [
        json!("grpc-status: 0"),
        json!(["a"]),
        json!({"grpc-status": 0}),
        json!({"grpc-status": null}),
        json!({"grpc-status": "0\r\nx: y"}),
        json!({":status": "200"}),
        json!({"bad name": "x"}),
        json!({"": "x"}),
        json!({"Connection": "close"}),
        json!({"transfer-encoding": "chunked"}),
        json!({"content-length": "1"}),
        json!({"X-A": "1", "x-a": "2"}),
        json!(too_many),
    ];
    for trailers in bad {
        let err = parse(json!({"status": 200, "trailers": trailers})).unwrap_err().to_string();
        assert!(err.contains("answer.trailers"), "{trailers}: {err}");
    }
}
