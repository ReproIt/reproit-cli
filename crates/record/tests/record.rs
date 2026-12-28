use reproit_record::{
    Body, Call, CallKey, Capture, CaptureId, CaptureStatus, Effect, EngineFrame, EngineMsg,
    ErrorIdentity, FORMAT, HttpRequest, JOB_METHOD, Kind, Limits, MAX_VALUE_NAME_BYTES, OpId,
    Origin, Outcome, PgStep, RecordError, Reply, ShimFrame, ShimMsg, SkipReason, Ticks, TraceId,
};
use serde_json::json;

fn pg(sql: &str, params: &[Option<&str>]) -> Call {
    Call::Postgres {
        steps: vec![PgStep {
            sql: sql.to_owned(),
            params: params.iter().map(|p| p.map(|t| Body::Text(t.to_owned()))).collect(),
            execute: true,
            ..PgStep::default()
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
        job: None,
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
        origin: Origin::Recorded,
        kind: Kind::Failure,
        answers: std::collections::BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: std::collections::BTreeMap::new(),
    }
}

#[test]
fn captures_round_trip_floats_exactly() {
    let original = capture();
    let back = Capture::from_json(&original.to_json().unwrap()).unwrap();
    assert_eq!(back, original);
    assert_eq!(back.ticks.clock[1].to_bits(), (0.1_f64 + 0.2).to_bits());
    // A capture without the status and trace fields reads as an ordinary failure.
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
        assert!(bad.validate(Limits::DEFAULT).is_err(), "{name}");
    }
    let mut json: serde_json::Value =
        serde_json::from_slice(&capture().to_json().unwrap()).unwrap();
    json["format"] = json!(2);
    let err = Capture::from_json(json.to_string().as_bytes()).unwrap_err();
    assert_eq!(err, RecordError::Format { found: 2, expected: FORMAT });
    json["format"] = json!(FORMAT);
    // A field from a newer CLI is ignored at every level, so old CLIs read new captures.
    for at in ["", "/outcome", "/request", "/ticks", "/effects/0"] {
        json.pointer_mut(at).unwrap()["surprise"] = json!(1);
    }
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
    let line = r#"{"id":6,"t":"skip","op":"ab","target":"/up","reason":"too_large"}"#;
    let skip = serde_json::from_str::<ShimFrame>(line).unwrap().msg;
    assert!(matches!(skip, ShimMsg::Skip { reason: SkipReason::TooLarge, .. }));
    let reply = EngineMsg::Ticks {
        ticks: Ticks::default(),
        payload: Some(Body::from_bytes(b"{}")),
        metadata: vec![],
    };
    let reply = serde_json::to_value(EngineFrame { id: 5, msg: reply }).unwrap();
    assert_eq!(reply["payload"], json!({"text": "{}"}));
}

/// A failed assert has no exception, so lists show its reason as an `assertion` error.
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
fn http_trailers_are_optional_in_the_json() {
    // A reply without trailers loads with none, and saves the same JSON again.
    let old = json!({"http": {"status": 200, "headers": [["a", "b"]], "body": {"text": "ok"}}});
    let reply: Reply = serde_json::from_value(old.clone()).unwrap();
    let Reply::Http { trailers, .. } = &reply else { panic!("{reply:?}") };
    assert_eq!(trailers.as_slice(), []);
    assert_eq!(serde_json::to_value(&reply).unwrap(), old);
    let grpc = Reply::Http {
        status: 200,
        headers: vec![],
        body: Body::default(),
        trailers: vec![("grpc-status".to_owned(), "5".to_owned())],
    };
    let text = serde_json::to_value(&grpc).unwrap();
    assert_eq!(text["http"]["trailers"], json!([["grpc-status", "5"]]));
    assert_eq!(serde_json::from_value::<Reply>(text).unwrap(), grpc);
}

/// `backend_env` keeps a scheme and a path only, so a capture never holds a login or host.
#[test]
fn backend_env_refuses_logins_and_hosts() {
    let mut capture = capture();
    let shapes = [("DATABASE_URL", "postgresql:///shop"), ("KAFKA_BROKERS", "")];
    let map = shapes.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    capture.backend_env = Some(map);
    let json = capture.to_json().unwrap();
    assert_eq!(Capture::from_json(&json).unwrap(), capture);
    for good in ["jdbc:postgresql:///shop", "jdbc:mariadb:///", "jdbc:sqlserver:///shop"] {
        capture.backend_env = Some([("DATABASE_URL".to_owned(), good.to_owned())].into());
        assert!(capture.validate(Limits::DEFAULT).is_ok(), "{good}");
    }
    for bad in [
        "postgres://u:secret@db/shop",
        "postgres:///shop?password=x",
        "redis://cache",
        "jdbc:postgresql://db/shop",
        "jdbc:sqlserver://db;user=sa",
        "jdbc:h2:///shop",
        "jdbc::///shop",
        "file:postgresql:///shop",
    ] {
        let entry = [("DATABASE_URL".to_owned(), bad.to_owned())].into();
        capture.backend_env = Some(entry);
        assert!(capture.validate(Limits::DEFAULT).is_err(), "{bad}");
    }
    capture.backend_env = None;
    let old = capture.to_json().unwrap();
    assert!(!String::from_utf8(old).unwrap().contains("backend_env"), "old captures stay alike");
}

/// Replay puts the timezone in the environment of the app, so only a timezone may be there.
#[test]
fn timezone_is_a_name_or_a_rule_and_old_captures_have_none() {
    let mut capture = capture();
    assert!(!String::from_utf8(capture.to_json().unwrap()).unwrap().contains("timezone"));
    for good in ["UTC", "UTC0", "UTC+8", "America/Los_Angeles", "<+03>-3", "PST8PDT,M3.2.0,M11.1.0"]
    {
        capture.timezone = Some(good.to_owned());
        assert_eq!(Capture::from_json(&capture.to_json().unwrap()).unwrap(), capture);
    }
    for bad in ["", "/etc/passwd", ":UTC", "UTC\n", "a b", &"a".repeat(129)] {
        capture.timezone = Some(bad.to_owned());
        assert!(capture.validate(Limits::DEFAULT).is_err(), "{bad:?}");
    }
}
