use reproit_record::{
    Answer, Body, Call, CallKey, Capture, CaptureId, CaptureStatus, Effect, EngineFrame, EngineMsg,
    ErrorIdentity, FORMAT, Fault, HttpRequest, JOB_METHOD, Limits, MAX_VALUE_NAME_BYTES, OpId,
    Outcome, PgStep, PgType, Protocol, RecordError, RedisValue, Reply, ShimFrame, ShimMsg, Ticks,
    TraceId,
};
use serde_json::json;

fn pg(sql: &str, params: &[Option<&str>]) -> Call {
    Call::Postgres {
        steps: vec![PgStep {
            sql: sql.to_owned(),
            params: params.iter().map(|p| p.map(|t| Body::Text(t.to_owned()))).collect(),
            execute: true,
        }],
    }
}

fn http(method: &str, url: &str, body: &str) -> Call {
    Call::Http {
        method: method.to_owned(),
        url: url.to_owned(),
        headers: vec![("x-trace".to_owned(), "abc".to_owned())],
        body: Body::Text(body.to_owned()),
    }
}

fn redis(args: &[&str]) -> Call {
    Call::Redis { args: args.iter().map(|a| Body::Text((*a).to_owned())).collect() }
}

#[test]
fn call_keys_name_the_verb_and_ignore_noise() {
    // (call, same-key call, expected key prefix)
    let cases = [
        (pg("SELECT 1", &[]), pg("  SELECT\n 1 ", &[]), "pg:select:"),
        (
            pg("UPDATE t SET a=$1", &[Some("1")]),
            pg("UPDATE t  SET a=$1", &[Some("1")]),
            "pg:update:",
        ),
        (http("GET", "http://a/x?b=2&a=1", ""), http("get", "http://a/x?a=1&b=2", ""), "http:get:"),
        (redis(&["GET", "k"]), redis(&["GET", "k"]), "redis:get:"),
        (Call::Postgres { steps: vec![] }, Call::Postgres { steps: vec![] }, "pg:startup:"),
    ];
    for (call, same, prefix) in cases {
        let key = call.key();
        assert!(key.as_str().starts_with(prefix), "{key}");
        assert_eq!(key, same.key(), "{call:?}");
        assert_eq!(CallKey::try_from(key.to_string()), Ok(key.clone()));
    }
}

#[test]
fn call_keys_differ_when_identity_differs() {
    let pairs = [
        (pg("SELECT $1", &[Some("1")]), pg("SELECT $1", &[Some("2")])),
        (pg("SELECT $1", &[Some("1")]), pg("SELECT $1", &[None])),
        (http("GET", "http://a/x", ""), http("POST", "http://a/x", "")),
        (http("POST", "http://a/x", "1"), http("POST", "http://a/x", "2")),
        (redis(&["GET", "a"]), redis(&["GET", "b"])),
    ];
    for (a, b) in pairs {
        assert_ne!(a.key(), b.key(), "{a:?} vs {b:?}");
    }
}

#[test]
fn http_keys_ignore_headers() {
    let mut other = http("GET", "http://a/x", "");
    if let Call::Http { headers, .. } = &mut other {
        headers.push(("authorization".to_owned(), "secret".to_owned()));
    }
    assert_eq!(http("GET", "http://a/x", "").key(), other.key());
}

#[test]
fn invalid_ids_and_keys_are_refused() {
    for bad in ["", "pg:select", "xx:select:0123456789ab", "pg:SELECT:0123456789ab", "pg:a:0123"] {
        assert!(CallKey::try_from(bad.to_owned()).is_err(), "{bad}");
    }
    for bad in ["", "has space", &"a".repeat(65), "semi;colon"] {
        assert!(OpId::try_from(bad.to_owned()).is_err(), "{bad}");
    }
    for bad in ["f-1-2", "f-1797166492921-18BB0D50", "x-1797166492921-18bb0d50"] {
        assert!(CaptureId::try_from(bad.to_owned()).is_err(), "{bad}");
    }
    assert_eq!(CaptureId::new(1_797_166_492_921, 0x18bb_0d50).as_str(), "f-1797166492921-18bb0d50");
}

fn capture() -> Capture {
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_797_166_492_921, 7),
        recorded_at_ms: 1_797_166_492_921,
        op_id: OpId::try_from("0123456789abcdef".to_owned()).unwrap(),
        status: CaptureStatus::ProcessCrashed,
        request: HttpRequest {
            method: "GET".to_owned(),
            target: "/orders/7".to_owned(),
            headers: vec![("host".to_owned(), "app".to_owned())],
            body: Body::default(),
        },
        outcome: Outcome::new(500, None),
        effects: vec![Effect::new(
            pg("SELECT 1", &[]),
            Reply::Postgres { wire: Body::from_bytes(&[0x5a, 0, 0, 0, 5, b'I']) },
        )],
        boot: vec![],
        support: vec![],
        ticks: Ticks {
            clock: vec![1_765_800_000_000.123_4, 0.1 + 0.2],
            rand: vec![0.123_456_789_012_345_67, 0.0],
            uuid: vec!["0b9c3f6e-8d2a-4c1e-9f7a-2e5d8c4b1a03".to_owned()],
            env: [("A".to_owned(), None)].into_iter().collect(),
            auth: vec![json!({"sub": "42", "exp": 1_765_803_600}), json!(null)],
            values: [("flags".to_owned(), vec![json!({"beta": true}), json!(3)])].into(),
        },
        trace_id: Some(TraceId::try_from("4bf92f3577b34da6a3ce929d0e0e4736".to_owned()).unwrap()),
        parent_op_id: Some(OpId::try_from("fedcba9876543210".to_owned()).unwrap()),
        service: Some("billing".to_owned()),
        origin: reproit_record::Origin::Recorded,
        kind: reproit_record::Kind::Failure,
        answers: std::collections::BTreeMap::new(),
        name: None,
    }
}

#[test]
fn captures_round_trip_floats_exactly() {
    let original = capture();
    let back = Capture::from_json(&original.to_json().unwrap()).unwrap();
    assert_eq!(back, original);
    assert_eq!(back.ticks.clock[1].to_bits(), (0.1_f64 + 0.2).to_bits());
    // A capture from before the status field reads as an ordinary failure.
    // A capture from before the status and trace fields reads as an ordinary failure.
    let mut old: serde_json::Value = serde_json::from_slice(&original.to_json().unwrap()).unwrap();
    let fields = old.as_object_mut().unwrap();
    assert_eq!(fields.remove("status"), Some(json!("process_crashed")));
    for name in ["trace_id", "parent_op_id", "service"] {
        assert!(fields.remove(name).is_some(), "{name}");
    }
    let old = Capture::from_json(&serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(old.status, CaptureStatus::Failed);
    assert_eq!((old.trace_id, old.parent_op_id, old.service), (None, None, None));
}

#[test]
fn invalid_captures_are_refused() {
    type Mutate = fn(&mut Capture);
    let cases: [(&str, Mutate); 15] = [
        ("empty name", |c| c.name = Some(String::new())),
        ("padded name", |c| c.name = Some(" a".to_owned())),
        ("two-line name", |c| c.name = Some("a\nb".to_owned())),
        ("format", |c| c.format = 99),
        ("method", |c| c.request.method = "get".to_owned()),
        ("target", |c| c.request.target = "orders".to_owned()),
        ("status", |c| c.outcome.status = 42),
        ("rand", |c| c.ticks.rand.push(1.0)),
        ("clock", |c| c.ticks.clock.push(f64::NAN)),
        ("uuid", |c| c.ticks.uuid.push("nope".to_owned())),
        ("empty value list", |c| _ = c.ticks.values.insert("a".to_owned(), vec![])),
        ("empty value name", |c| _ = c.ticks.values.insert(String::new(), vec![json!(1)])),
        ("value name break", |c| _ = c.ticks.values.insert("a\nb".to_owned(), vec![json!(1)])),
        ("long value name", |c| _ = c.ticks.values.insert("n".repeat(257), vec![json!(1)])),
        ("key", |c| c.effects[0].key = redis(&["GET"]).key()),
    ];
    for (name, mutate) in cases {
        let mut bad = capture();
        mutate(&mut bad);
        assert!(bad.validate(reproit_record::Limits::DEFAULT).is_err(), "{name}");
    }
    let mut json: serde_json::Value =
        serde_json::from_slice(&capture().to_json().unwrap()).unwrap();
    json["format"] = json!(2);
    let err = Capture::from_json(json.to_string().as_bytes()).unwrap_err();
    assert_eq!(err, RecordError::Format { found: 2, expected: FORMAT });
    json["format"] = json!(FORMAT);
    // A field from a newer CLI is ignored at every level, so old CLIs read new captures.
    json["surprise"] = json!(1);
    json["outcome"]["surprise"] = json!(1);
    json["request"]["surprise"] = json!(1);
    json["ticks"]["surprise"] = json!(1);
    json["effects"][0]["surprise"] = json!(1);
    assert_eq!(Capture::from_json(json.to_string().as_bytes()).unwrap(), capture());
    let mut json: serde_json::Value =
        serde_json::from_slice(&capture().to_json().unwrap()).unwrap();
    json["ticks"]["values"]["flags"] = json!({"not": "a list"});
    assert!(Capture::from_json(json.to_string().as_bytes()).is_err());
}

/// Recorded values count against `max_ticks`, and one value is at most `max_body_bytes` as JSON.
#[test]
fn recorded_values_are_bounded_at_the_tick_and_body_limits() {
    let mut ticks = Ticks::default();
    ticks.values.insert("flags".to_owned(), vec![json!(1); 3]);
    ticks.values.insert("cache".to_owned(), vec![json!(2); 2]);
    ticks.clock.push(1.0);
    assert_eq!(ticks.len(), 6);
    let limits = |max_ticks, max_body_bytes| Limits { max_effects: 1, max_body_bytes, max_ticks };
    assert!(ticks.validate(limits(6, 16)).is_ok());
    let over = RecordError::TooLarge { what: "ticks", size: 6, limit: 5 };
    assert_eq!(ticks.validate(limits(5, 16)), Err(over));
    // `"abcdefgh"` is 10 bytes of JSON.
    ticks.values.insert("name".to_owned(), vec![json!("abcdefgh")]);
    assert!(ticks.validate(limits(7, 10)).is_ok());
    let over = RecordError::TooLarge { what: "ticks.values value", size: 10, limit: 9 };
    assert_eq!(ticks.validate(limits(7, 9)), Err(over));
    let name = "n".repeat(MAX_VALUE_NAME_BYTES);
    let ticks = Ticks { values: [(name, vec![json!(null)])].into(), ..Ticks::default() };
    assert!(ticks.validate(Limits::DEFAULT).is_ok());
}

#[test]
fn names_are_trimmed_bounded_single_line_and_labelled() {
    use reproit_record::{MAX_NAME_CHARS, clean_name, label};
    assert_eq!(clean_name("  no coupon \t").unwrap().as_deref(), Some("no coupon"));
    assert_eq!(clean_name("   ").unwrap(), None);
    assert!(clean_name(&"x".repeat(MAX_NAME_CHARS)).is_ok());
    assert!(clean_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
    assert!(clean_name("a\nb").is_err() && clean_name("a\u{7}b").is_err());
    let mut named = capture();
    named.name = Some("no coupon".to_owned());
    let back = Capture::from_json(&named.to_json().unwrap()).unwrap();
    assert_eq!(label(back.name.as_deref(), &back.id), format!("no coupon ({})", back.id));
    assert_eq!(label(None, &back.id), back.id.to_string());
}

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
    let names = "use one of int4, int8, float8, bool, text, jsonb, or null";
    for (types, row, want) in [
        (json!(["integer"]), json!([1]), names),
        (json!([1]), json!([1]), names),
        (json!([]), json!([1]), "one entry per column (1)"),
        (json!(["int4"]), json!([5_000_000_000_i64]), "does not fit int4"),
        (json!(["bool"]), json!([1]), "does not fit bool"),
        (json!([null]), json!([u64::MAX]), "does not fit int8"),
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
    assert_eq!(
        Answer::parse(Protocol::Redis, &json!(3)).unwrap(),
        Answer::Redis(RedisValue::Int(3))
    );
}

#[test]
fn control_frames_use_the_documented_json() {
    let line = r#"{"id":3,"t":"end","op":"ab","outcome":{"status":500,"error":null}}"#;
    let frame: ShimFrame = serde_json::from_str(line).unwrap();
    assert_eq!(frame.id, 3);
    assert!(matches!(frame.msg, ShimMsg::End { ref ticks, .. } if ticks.is_empty()));
    let line = r#"{"id":4,"t":"end","op":"ab","outcome":{"status":200,"error":null,
        "capture_reason":"total mismatch"}}"#;
    let frame: ShimFrame = serde_json::from_str(line).unwrap();
    assert!(matches!(frame.msg, ShimMsg::End { ref outcome, .. } if outcome.is_failure()));
    let line = r#"{"id":5,"t":"start","op":"ab","trace":"t1","parent":"p1",
        "req":{"method":"JOB","target":"/charge","headers":[],"body":{"text":"{}"}}}"#;
    let ShimMsg::Start { link, req, .. } = serde_json::from_str::<ShimFrame>(line).unwrap().msg
    else {
        panic!("not a start frame");
    };
    assert_eq!((link.trace.unwrap().as_str(), link.parent.unwrap().as_str()), ("t1", "p1"));
    assert_eq!(req.method, JOB_METHOD);
    let reply =
        EngineMsg::Ticks { ticks: Ticks::default(), payload: Some(Body::from_bytes(b"{}")) };
    let reply = serde_json::to_value(EngineFrame { id: 5, msg: reply }).unwrap();
    assert_eq!(reply["payload"], json!({"text": "{}"}));
}

/// `reproit list` showed `-` for a capture from a failed assert, while replay showed the reason.
#[test]
fn a_failed_assert_is_shown_as_an_assertion_error() {
    let mut outcome = Outcome::new(200, None);
    assert_eq!(outcome.shown_error(), None);
    outcome.capture_reason = Some("billed twice".to_owned());
    let shown = outcome.shown_error().unwrap();
    assert_eq!((shown.kind.as_str(), shown.message.as_str()), ("assertion", "billed twice"));
    let thrown =
        ErrorIdentity { kind: "TypeError".to_owned(), message: "x".to_owned(), frame: None };
    outcome.error = Some(thrown.clone());
    assert_eq!(outcome.shown_error(), Some(thrown));
}

#[test]
fn writes_are_classified_by_protocol() {
    let mongo = |command: &str| Call::Mongo {
        db: "app".to_owned(),
        command: command.to_owned(),
        doc: Body::default(),
    };
    let mysql = |sql: &str| Call::Mysql { sql: sql.to_owned(), params: vec![], execute: true };
    let writes = [
        pg("insert into t values (1)", &[]),
        pg("WITH x AS (DELETE FROM t RETURNING 1) SELECT * FROM x", &[]),
        mysql("UPDATE t SET a = 1"),
        redis(&["set", "k", "v"]),
        redis(&["HSET", "h", "f", "v"]),
        http("POST", "http://a/b", ""),
        http("delete", "http://a/b", ""),
        mongo("insert"),
    ];
    let reads = [
        pg("SELECT * FROM t FOR UPDATE", &[]),
        mysql("SELECT 1"),
        redis(&["GET", "k"]),
        http("GET", "http://a/b", ""),
        mongo("find"),
    ];
    assert!(writes.iter().all(Call::is_write));
    assert!(!reads.iter().any(Call::is_write));
}

#[test]
fn fault_answers_parse_for_every_protocol_and_reject_bad_shapes() {
    let protocols =
        [Protocol::Http, Protocol::Postgres, Protocol::Redis, Protocol::Mysql, Protocol::Mongo];
    for protocol in protocols {
        let parse = |v: serde_json::Value| Answer::parse(protocol, &v);
        let refused = parse(serde_json::json!({"error": "connection_refused"})).unwrap();
        assert_eq!(refused, Answer::Fault { protocol, fault: Fault::ConnectionRefused });
        let timeout = parse(serde_json::json!({"error": "timeout"})).unwrap();
        assert_eq!(timeout, Answer::Fault { protocol, fault: Fault::Timeout { after_ms: 0 } });
        let slow = parse(serde_json::json!({"error": "timeout", "after_ms": 60_000})).unwrap();
        assert_eq!(slow.protocol(), protocol);
        for bad in [
            serde_json::json!({"error": "timeout", "after_ms": 60_001}),
            serde_json::json!({"error": "timeout", "after_ms": 1.5}),
            serde_json::json!({"error": "timeout", "after_ms": "5"}),
            serde_json::json!({"error": "timeout", "after_ms": -1}),
            serde_json::json!({"error": "timeout", "status": 200}),
            serde_json::json!({"error": "connection_refused", "after_ms": 5}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{protocol:?} {bad}");
        }
    }
    assert!(Answer::parse(Protocol::Http, &serde_json::json!({"error": "boom"})).is_err());
}

#[test]
fn error_message_answers_become_protocol_errors() {
    let msg = serde_json::json!({"error": "disk on fire"});
    assert_eq!(
        Answer::parse(Protocol::Postgres, &msg).unwrap(),
        Answer::PgError { code: "XX000".to_owned(), message: "disk on fire".to_owned() }
    );
    assert_eq!(
        Answer::parse(Protocol::Mysql, &msg).unwrap(),
        Answer::MysqlError { code: 1105, message: "disk on fire".to_owned() }
    );
    assert_eq!(
        Answer::parse(Protocol::Redis, &msg).unwrap(),
        Answer::Redis(RedisValue::Error("disk on fire".to_owned()))
    );
    let Answer::Mongo(doc) = Answer::parse(Protocol::Mongo, &msg).unwrap() else { panic!() };
    assert_eq!(
        serde_json::Value::Object(doc),
        serde_json::json!(
            {"ok": 0, "errmsg": "disk on fire", "code": 1}
        )
    );
}
