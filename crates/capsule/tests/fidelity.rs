//! A redacted capture must replay: a body keeps its layout, both forms of a secret compare as
//! equal, the services of a trace agree on placeholders, and no output shows a secret.

use std::collections::BTreeSet;

use reproit_capsule::{Hider, Known, Redactor, link};
use reproit_record::{
    Body, Call, Capture, CaptureId, Effect, HttpRequest, HttpResponse, MssqlKind, MssqlParam,
    PgStep, Reply,
};
use serde_json::json;

const SECRET: &str = "hunter2-hunter2";

fn capture(request: &str) -> Capture {
    let value = json!({
        "format": 1, "id": CaptureId::new(1_700_000_000_000, 7), "recorded_at_ms": 1,
        "op_id": "op1", "status": "failed",
        "request": {"method": "POST", "target": "/", "headers": [], "body": {"text": request}},
        "outcome": {"status": 500, "error": null}, "effects": [], "boot": [], "support": [], "ticks": reproit_record::Ticks::default(),
        "origin": "recorded", "kind": "failure",
    });
    let mut capture: Capture = serde_json::from_value(value).unwrap();
    capture.format = reproit_record::FORMAT;
    capture
}

fn redact(capture: &mut Capture) {
    Redactor::new(&[], &[]).redact(capture);
}

fn text(body: &Body) -> &str {
    body.as_text().unwrap()
}

fn postgres(param: &str, wire: &[u8]) -> Effect {
    let step = PgStep {
        sql: "SELECT $1".into(),
        params: vec![Some(Body::Text(param.into()))],
        ..PgStep::default()
    };
    Effect::new(
        Call::Postgres { steps: vec![step] },
        Reply::Postgres { wire: Body::from_bytes(wire) },
    )
}

fn http(url: &str, body: &str, reply: &str) -> Effect {
    let call = Call::Http {
        method: "POST".into(),
        url: url.into(),
        headers: Vec::new(),
        body: Body::Text(body.into()),
    };
    let body = Body::Text(reply.into());
    Effect::new(call, Reply::Http { status: 200, headers: vec![], body, trailers: vec![] })
}

fn bson(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.push(2);
        body.extend(name.as_bytes());
        body.push(0);
        body.extend(i32::try_from(value.len() + 1).unwrap().to_le_bytes());
        body.extend(value.as_bytes());
        body.push(0);
    }
    let len = i32::try_from(body.len() + 5).unwrap().to_le_bytes();
    [&len[..], &body, &[0]].concat()
}

fn mongo(doc: &[u8]) -> Call {
    Call::Mongo { db: "app".into(), command: "find".into(), doc: Body::from_bytes(doc) }
}

/// `body_order` and `json_escapes`: an app can forward or hash its raw body.
#[test]
fn a_redacted_body_keeps_each_other_byte() {
    let body = "{ \"zeta\" : 1.50,\n\t\"password\": \"hunter2-hunter2\", \"alpha\":\"ma\\u00f1ana\",\
        \"list\":[ 1 , {\"token\" :123456789 }], \"again\":\"\\u0027hunter2-hunter2\\u0027 \\u2028\"}";
    let mut cap = capture(body);
    redact(&mut cap);
    let got = text(&cap.request.body);
    let token = &got[got.find("tok_").unwrap()..][..20];
    let number = &got[got.rfind(" :\"tok_").unwrap() + 3..][..20];
    let want = body.replace(SECRET, token).replace("123456789", &format!("\"{number}\""));
    assert_eq!(got, want);
}

/// `password_hint: "none"` is no secret by its value, and a short secret stays where it is not named.
#[test]
fn a_short_secret_keeps_the_rest_of_the_body() {
    let body = r#"{"note":"none of it", "password_hint":"none"}"#;
    let mut cap = capture(body);
    cap.effects.push(postgres(r#"{"password_hint":"none"} [req]"#, b""));
    redact(&mut cap);
    assert!(text(&cap.request.body).starts_with(r#"{"note":"none of it", "password_hint":"tok_"#));
    let Call::Postgres { steps } = &cap.effects[0].call else { unreachable!() };
    let recorded = text(steps[0].params[0].as_ref().unwrap());
    // In replay the app writes its note from the redacted request.
    let token = &text(&cap.request.body)[39..59];
    let live = postgres(&recorded.replace("none", token), b"").call;
    let known = Known::of(&cap);
    assert_eq!(known.comparable(&live), known.comparable(&cap.effects[0].call));
}

/// `db_token`: the app reads the exact secret from its database and sends it on.
#[test]
fn a_secret_from_a_store_compares_as_its_placeholder() {
    let mut cap = capture(&json!({"password": SECRET}).to_string());
    cap.effects.push(postgres(SECRET, b"D\0\0\0\x19\0\x01\0\0\0\x0fhunter2-hunter2"));
    redact(&mut cap);
    let known = Known::of(&cap);
    let recorded = known.comparable(&cap.effects[0].call);
    assert_eq!(recorded, known.comparable(&postgres(SECRET, b"").call));
    assert_ne!(recorded, known.comparable(&postgres("another-secret", b"").call));
    assert_eq!(cap.kept_secrets.keys().collect::<Vec<_>>(), [SECRET]);
}

/// .NET writes `\\u0027` and `\\u002B` in the JSON that it stores.
#[test]
fn a_stored_secret_with_other_escapes_is_known() {
    let secret = "it's/a+secret";
    let mut cap = capture(&json!({"password": secret}).to_string());
    let stored = r#"{"v":"it\u0027s\/a\u002Bsecret"}"#;
    cap.effects.push(postgres(secret, stored.as_bytes()));
    redact(&mut cap);
    let known = Known::of(&cap);
    let recorded = known.comparable(&cap.effects[0].call);
    assert_eq!(recorded, known.comparable(&postgres(secret, b"").call));
}

/// The map adds no secret that the capture would not hold without it.
#[test]
fn a_secret_that_left_the_capture_is_not_kept() {
    let mut cap = capture(&json!({"password": SECRET}).to_string());
    cap.effects.push(postgres(SECRET, b"D"));
    redact(&mut cap);
    assert!(cap.kept_secrets.is_empty());
    let json = String::from_utf8(cap.to_json().unwrap()).unwrap();
    assert!(!json.contains(SECRET) && !json.contains("kept_secrets"));
}

/// The hex of a placeholder holds each digit by chance, and this is no place of a short secret.
#[test]
fn a_placeholder_holds_no_short_secret() {
    for digit in 0..10 {
        let mut cap = capture(&json!({"password": SECRET, "pin_token": digit}).to_string());
        cap.effects.push(http("http://a/", &json!({"to": SECRET}).to_string(), ""));
        redact(&mut cap);
        assert!(cap.kept_secrets.is_empty(), "{:?}", cap.kept_secrets);
    }
}

/// `mongo_secret`: a MongoDB command loses the secret, and its lengths stay right.
#[test]
fn a_mongodb_command_has_the_placeholder_of_the_request() {
    let mut cap = capture(&json!({"password": SECRET}).to_string());
    let reply = Reply::Mongo { wire: Body::default() };
    cap.effects.push(Effect::new(mongo(&bson(&[("insert", "users"), ("pw", SECRET)])), reply));
    redact(&mut cap);
    let got = text(&cap.request.body);
    let token = &got[got.find("tok_").unwrap()..][..20];
    let want = mongo(&bson(&[("insert", "users"), ("pw", token)]));
    assert_eq!(cap.effects[0].call, want);
    assert_eq!(cap.effects[0].key, want.key());
}

/// `SqlClient` declares a text parameter with the length of its value.
#[test]
fn a_placeholder_in_sql_server_text_ignores_the_declared_length() {
    let call = |value: &str| {
        let bytes = u16::try_from(value.len() * 2).unwrap().to_le_bytes();
        let info = [&[0, 0xE7][..], &bytes, &[9, 4, 0xD0, 0, 0x34]].concat();
        Call::Mssql {
            kind: MssqlKind::Executesql,
            sql: "SELECT @p".into(),
            declared: format!("@p nvarchar({})", value.len()),
            params: vec![MssqlParam {
                name: "@p".into(),
                type_info: Body::from_bytes(&info),
                value: Some(Body::Text(value.into())),
            }],
        }
    };
    let mut cap = capture(&json!({"password": SECRET}).to_string());
    cap.effects.push(Effect::new(call(SECRET), Reply::Mssql { wire: Body::default() }));
    redact(&mut cap);
    let got = text(&cap.request.body).to_owned();
    let live = call(&got[got.find("tok_").unwrap()..][..20]);
    let known = Known::of(&cap);
    assert_eq!(known.comparable(&live), known.comparable(&cap.effects[0].call));
    assert_ne!(known.comparable(&call("abc")), known.comparable(&call("abcd")));
}

/// `trace_secret`: two services redact one request under two keys.
#[test]
fn the_services_of_a_trace_agree_on_placeholders() {
    let sent = json!({"card": {"password": SECRET}, "n": 1}).to_string();
    let mut caller = capture(&json!({"password": SECRET}).to_string());
    caller.effects.push(http("http://pay/charge?a=1", &sent, r#"{"token":"reply-secret-1"}"#));
    let mut hop = capture(&sent);
    hop.request = HttpRequest { target: "/charge?a=1".into(), ..hop.request };
    hop.outcome.response = Some(HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: Body::Text(r#"{"token":"reply-secret-1"}"#.into()),
    });
    hop.effects.push(postgres(SECRET, b"D hunter2-hunter2"));
    redact(&mut caller);
    redact(&mut hop);
    let Call::Http { body, .. } = &caller.effects[0].call else { unreachable!() };
    let sent = text(body).to_owned();
    assert_ne!(sent, text(&hop.request.body));

    link(&mut caller, &mut hop);
    assert_eq!(sent, text(&hop.request.body));
    let known = Known::of(&hop);
    let token = &sent[sent.find("tok_").unwrap()..][..20];
    for live in [token, SECRET] {
        let live = known.comparable(&postgres(live, b"").call);
        assert_eq!(live, known.comparable(&hop.effects[0].call));
    }
    assert_eq!(caller.kept_secrets, hop.kept_secrets);
}

/// `replay_leak`: the app gets the exact replies, so its errors and calls can quote any secret.
#[test]
fn an_output_hides_the_known_secrets_in_each_form() {
    let secrets: BTreeSet<String> = [SECRET, "pw42x", "a/secret value"].map(str::to_owned).into();
    let hider = Hider::new(&Redactor::new(&[], &[]), &secrets);
    let quoted = [
        "Key (pw)=(hunter2-hunter2) already exists",
        "syntax error near 'pw42x'",
        "at /login?pw=a%2Fsecret%20value",
        "0x68756e746572322d68756e7465723200",
    ];
    for line in quoted {
        let mut line = line.to_owned();
        hider.text(&mut line);
        assert!(
            line.contains("[REDACTED]") && !line.contains("hunter2") && !line.contains("%2F"),
            "{line}"
        );
        assert!(!line.contains("pw42x") && !line.contains("68756e74"), "{line}");
    }
    let mut calls = [
        mongo(&bson(&[("find", "users"), ("note", "is hunter2-hunter2"), ("k", "pw42x")])),
        postgres("pw42x", b"").call,
        http("http://a/?q=hunter2-hunter2", r#"{"a":"pw42x"}"#, "").call,
    ];
    for call in &mut calls {
        hider.call(call);
        let raw = match &*call {
            Call::Mongo { doc, .. } => doc.to_bytes().unwrap(),
            other => serde_json::to_vec(other).unwrap(),
        };
        let shown = String::from_utf8_lossy(&raw);
        assert!(!shown.contains(SECRET) && !shown.contains("pw42x"), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
    }
}
