//! The cases of `redaction_cases.json`, which the Node and Python redactor tests run too.

use std::collections::BTreeMap;

use reproit_capsule::{Redactor, masked_inbound, metadata};
use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, ErrorIdentity, FORMAT, HttpRequest,
    Kind, OpId, Origin, Outcome, PgStep, Reply, Ticks,
};
use serde_json::{Value, json};

const CASES: &str = include_str!("redaction_cases.json");
/// `[text, masked, masked by Cloud]`. The Node.js, Python, and Cloud suites run these cases too, so
/// that all four scanners agree. A `~` cuts each fake token.
const SECRETS: &str = include_str!("secret_cases.json");

fn cases(name: &str) -> Vec<(String, String)> {
    let all: Value = serde_json::from_str(CASES).unwrap();
    serde_json::from_value(all[name].clone()).unwrap()
}

fn types(name: &str) -> Vec<String> {
    let all: Value = serde_json::from_str(CASES).unwrap();
    serde_json::from_value(all[name].clone()).unwrap()
}

/// The text with each placeholder written as `tok_*`, since the key is new for each capture.
fn norm(text: &str) -> String {
    let mut parts = text.split("tok_");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let hex = part.bytes().take_while(u8::is_ascii_hexdigit).count();
        out.push_str(if hex == 16 { "tok_*" } else { "tok_" });
        out.push_str(&part[if hex == 16 { 16 } else { 0 }..]);
    }
    out
}

fn typed(content_type: &str) -> Vec<(String, String)> {
    vec![("Content-Type".to_owned(), content_type.to_owned())]
}

fn capture(target: &str, headers: Vec<(String, String)>, body: &str) -> Capture {
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_700_000_000_000, 7),
        recorded_at_ms: 1_700_000_000_000,
        op_id: OpId::try_from("op1".to_owned()).unwrap(),
        status: CaptureStatus::Failed,
        request: HttpRequest {
            method: "POST".to_owned(),
            target: target.to_owned(),
            headers,
            body: Body::Text(body.to_owned()),
        },
        job: None,
        outcome: Outcome::new(500, None),
        effects: Vec::new(),
        boot: Vec::new(),
        support: Vec::new(),
        ticks: Ticks::default(),
        trace_id: None,
        parent_op_id: None,
        service: None,
        origin: Origin::Recorded,
        kind: Kind::Failure,
        answers: BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: BTreeMap::new(),
    }
}

fn redact(capture: &mut Capture) {
    Redactor::new(&[], &[]).redact(capture);
}

#[test]
fn quoted_json_and_escaped_secrets_leave_free_text() {
    let redactor = Redactor::new(&[], &[]);
    for (input, want) in cases("text") {
        let mut text = input.clone();
        redactor.text(&mut text);
        assert_eq!(text, want, "{input}");
    }
}

#[test]
fn a_quoted_secret_leaves_the_error_message_of_the_metadata() {
    let mut cap = capture("/", Vec::new(), "");
    let message = r#"login failed: password='s3cret pw' {"token": "s3cret-token"}"#.to_owned();
    cap.outcome.error = Some(ErrorIdentity { kind: "E".into(), message, frame: None });
    redact(&mut cap);
    let meta = metadata(&Redactor::new(&[], &[]), &cap).to_string();
    assert!(!meta.contains("s3cret"), "{meta}");
}

/// A short secret stays exact inside the sealed bytes, but the outcome text leaves them.
#[test]
fn a_short_secret_leaves_the_error_message_and_the_reason() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases: Vec<[String; 3]> = serde_json::from_value(all["short"].clone()).unwrap();
    for ([body, message, want], inbound) in cases.iter().flat_map(|c| [(c, true), (c, false)]) {
        let mut cap = capture("/", Vec::new(), body);
        let error = ErrorIdentity { kind: "E".into(), message: message.clone(), frame: None };
        (cap.outcome.error, cap.outcome.capture_reason) = (Some(error), Some(message.clone()));
        let redactor = Redactor::new(&[], &[]);
        let redactor = if inbound { redactor } else { redactor.keep_inbound() };
        redactor.redact(&mut cap);
        assert_eq!(cap.outcome.capture_reason.as_ref(), Some(want), "{body}");
        assert_eq!(metadata(&redactor, &cap)["error_message"], **want, "{body}");
    }
}

#[test]
fn form_bodies_and_queries_are_masked_by_field_name() {
    for (input, want) in cases("form") {
        let form = typed("application/x-www-form-urlencoded; charset=utf-8");
        let target = if input.starts_with('{') { "/".to_owned() } else { format!("/cb?{input}") };
        let mut cap = capture(&target, form.clone(), &input);
        cap.effects.push(Effect::new(
            Call::Http {
                method: "GET".to_owned(),
                url: "http://auth/token".to_owned(),
                headers: Vec::new(),
                body: Body::default(),
            },
            Reply::Http {
                status: 200,
                headers: form,
                body: Body::Text(input.clone()),
                trailers: Vec::new(),
            },
        ));
        redact(&mut cap);
        assert_eq!(norm(cap.request.body.as_text().unwrap()), want, "{input}");
        let Reply::Http { body, .. } = &cap.effects[0].reply else { unreachable!() };
        assert_eq!(norm(body.as_text().unwrap()), want, "{input}");
        if target != "/" {
            assert_eq!(norm(&cap.request.target), format!("/cb?{want}"), "{input}");
            assert!(masked_inbound(&cap));
        }
    }
}

/// The shared cases hold the default rule. A field that the user adds still blocks its number.
#[test]
fn a_configured_field_masks_a_number_that_mentions_a_token() {
    let (one, all) = (r#""tok_*","token_version":1"#, r#""tok_*","token_version":"tok_*""#);
    for (field, want) in [("token_count", one), ("token", all)] {
        let mut cap = capture("/", Vec::new(), r#"{"token_count":3,"token_version":1}"#);
        Redactor::new(&[], &[field.to_owned()]).redact(&mut cap);
        let body = norm(cap.request.body.as_text().unwrap());
        assert_eq!(body, format!(r#"{{"token_count":{want}}}"#), "{field}");
    }
}

#[test]
fn a_form_secret_has_one_placeholder_encoded_and_decoded() {
    let form = typed("application/x-www-form-urlencoded");
    let mut cap = capture("/", form, "password=p%40ss+word-1");
    cap.effects.push(Effect::new(
        Call::Redis {
            args: vec![
                Body::Text("SET".into()),
                Body::Text("p@ss word-1".into()),
                Body::Text("p%40ss+word-1".into()),
            ],
        },
        Reply::Redis { wire: Body::default() },
    ));
    redact(&mut cap);
    let token = cap.request.body.as_text().unwrap().strip_prefix("password=").unwrap();
    let Call::Redis { args } = &cap.effects[0].call else { unreachable!() };
    assert_eq!((args[1].as_text(), args[2].as_text()), (Some(token), Some(token)));
    cap.effects[0].validate().unwrap();
}

/// The app can use a secret in another encoding, or one secret of a list.
#[test]
fn an_echo_of_a_secret_has_a_placeholder_in_each_encoding() {
    for (body, echo) in cases("echo") {
        let mut cap = capture("/", Vec::new(), &body);
        let args = vec![Body::Text("GET".into()), Body::Text(echo.clone())];
        cap.effects.push(Effect::new(Call::Redis { args }, Reply::Redis { wire: Body::default() }));
        redact(&mut cap);
        let Call::Redis { args } = &cap.effects[0].call else { unreachable!() };
        assert_eq!(norm(args[1].as_text().unwrap()), "tok_*", "{body}: {echo}");
    }
}

/// An app gets a short secret decoded, where it stays exact, so its longer encoded form stays too.
#[test]
fn a_short_secret_stays_exact_outside_its_field_in_each_encoding() {
    let mut cap = capture("/?token=a%20b%2Fc&note=a%20b%2Fc", Vec::new(), "");
    redact(&mut cap);
    assert_eq!(norm(&cap.request.target), "/?token=tok_*&note=a%20b%2Fc");
}

/// A queue message is JSON in a string. The app gets the string from the capture and can store it as
/// it is, so the recorded call must hold the same bytes. A number or a list stays exact in it, but
/// not in the error.
#[test]
fn json_in_a_string_is_the_same_in_the_body_and_in_a_call() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases: Vec<[String; 3]> = serde_json::from_value(all["inner"].clone()).unwrap();
    let cases = cases.into_iter();
    for [inner, want, secret] in cases.map(|case| case.map(|text| text.replace('~', ""))) {
        let body = json!({"Records": [{"body": inner}]}).to_string();
        let mut cap = capture("/", Vec::new(), &body);
        let params = vec![Some(Body::Text(inner.clone()))];
        let sql = "INSERT INTO q VALUES ($1)".to_owned();
        let step = PgStep { sql, params, execute: true, ..PgStep::default() };
        let call = Call::Postgres { steps: vec![step] };
        cap.effects.push(Effect::new(call, Reply::Postgres { wire: Body::default() }));
        let message = format!("bad: {secret}");
        cap.outcome.error = Some(ErrorIdentity { kind: "E".into(), message, frame: None });
        redact(&mut cap);
        let body: Value = serde_json::from_str(cap.request.body.as_text().unwrap()).unwrap();
        let given = body["Records"][0]["body"].as_str().unwrap();
        assert_eq!(norm(given), want);
        let mut live = cap.effects[0].call.clone();
        let Call::Postgres { steps } = &mut live else { unreachable!() };
        assert_eq!(steps[0].params[0].as_ref().unwrap().as_text(), Some(given));
        steps[0].params[0] = Some(Body::Text(given.to_owned()));
        assert_eq!(live.key(), cap.effects[0].key);
        assert!(!cap.outcome.error.unwrap().message.contains(&secret), "{secret}");
    }
}

#[test]
fn grpc_and_protobuf_bodies_stay_exact_and_their_headers_do_not() {
    // A length prefixed message that holds text which every rule would rewrite.
    let body = "\0\0\0\0\x22sk-abcdefgh1234 password='p4ss-w0rd'";
    let secret = "header-secret-123456";
    for content_type in types("opaque_types") {
        let mut headers = typed(&content_type);
        headers.push(("authorization".to_owned(), format!("Bearer {secret}")));
        let call = Call::Http {
            method: "POST".to_owned(),
            url: "http://rpc/S/M".to_owned(),
            headers: headers.clone(),
            body: Body::Text(format!("{body}{secret}")),
        };
        let reply = Reply::Http {
            status: 200,
            headers: headers.clone(),
            body: Body::Text(body.to_owned()),
            trailers: Vec::new(),
        };
        let mut cap = capture("/S/M", headers, body);
        cap.effects.push(Effect::new(call, reply));
        redact(&mut cap);
        assert_eq!(cap.request.body.as_text(), Some(body), "{content_type}");
        let Call::Http { body: sent, headers, .. } = &cap.effects[0].call else { unreachable!() };
        assert_eq!(sent.as_text(), Some(format!("{body}{secret}").as_str()), "{content_type}");
        assert!(headers[1].1.starts_with("Bearer tok_"), "{content_type}");
        let Reply::Http { body: got, headers, .. } = &cap.effects[0].reply else { unreachable!() };
        assert_eq!(got.as_text(), Some(body), "{content_type}");
        assert!(headers[1].1.starts_with("Bearer tok_"), "{content_type}");
    }
    for content_type in types("rewritten_types") {
        let mut cap = capture("/", typed(&content_type), body);
        redact(&mut cap);
        assert_ne!(cap.request.body.as_text(), Some(body), "{content_type}");
    }
}

#[test]
fn many_secrets_with_the_same_start_take_linear_time() {
    let form: Vec<String> = (0..20_000).map(|n| format!("token=token-value-{n:06}")).collect();
    let items: Vec<Value> =
        (0..20_000).map(|n| json!({"token": format!("token-value-{n:06}")})).collect();
    let form_type = typed("application/x-www-form-urlencoded");
    std::thread::scope(|scope| {
        for (headers, body) in [(form_type, form.join("&")), (Vec::new(), json!(items).to_string())]
        {
            scope.spawn(move || {
                let mut cap = capture("/", headers, &body);
                let start = std::time::Instant::now();
                redact(&mut cap);
                assert!(!cap.request.body.as_text().unwrap().contains("token-value-"));
                assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
            });
        }
    });
}

#[test]
fn adversarial_text_is_scanned_in_linear_time() {
    let redactor = Redactor::new(&[], &[]);
    let units = [
        "\"",
        "'",
        "\\",
        "password=",
        "password=\"",
        "a:\\\\\\",
        "-eyJ",
        "token: '\\",
        "sk-a-",
        "%0A",
        "bearer ",
        "://",
        "\u{1b}[",
        concat!("-----BEGIN ", "PRIVATE KEY-----"),
        "cookie:",
        "?x-amz-",
    ];
    std::thread::scope(|scope| {
        for unit in units {
            let redactor = &redactor;
            scope.spawn(move || {
                let mut text = unit.repeat((1 << 20) / unit.len());
                let start = std::time::Instant::now();
                redactor.text(&mut text);
                assert!(start.elapsed().as_secs() < 5, "{unit}: {:?}", start.elapsed());
            });
        }
    });
}

/// The prefixes, lengths, and boundaries of the Cloud (`src/scrub.rs` there). A `~` cuts each fake
/// token, so that no whole key shape is in the file.
#[test]
fn vendor_tokens_leave_free_text() {
    let redactor = Redactor::new(&[], &[]);
    for (cut, want) in cases("vendor") {
        let [input, want] = [&cut, &want].map(|text| text.replace('~', ""));
        let mut text = input.clone();
        redactor.text(&mut text);
        assert_eq!(text, want, "{cut}");
        let mut capture = capture("/hooks", vec![], &input);
        redact(&mut capture);
        let body = norm(capture.request.body.as_text().unwrap());
        assert_eq!(body, want.replace("[REDACTED]", "tok_*"), "{cut}");
    }
}

/// The app compares its claims, so a secret that only a claim name gives away stays there.
#[test]
fn a_claim_keeps_a_value_that_only_its_name_marks() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let claims: Vec<[String; 4]> = serde_json::from_value(all["claims"].clone()).unwrap();
    for [body, claim, secret, want] in claims {
        let mut cap = capture("/", typed("application/json"), &body);
        cap.ticks.auth = vec![serde_json::from_str(&claim).unwrap()];
        let args = vec![Body::Text("GET".into()), Body::Text(secret.clone())];
        cap.effects.push(Effect::new(Call::Redis { args }, Reply::Redis { wire: Body::default() }));
        redact(&mut cap);
        let want: Value = serde_json::from_str(&want).unwrap();
        assert_eq!(norm(&cap.ticks.auth[0].to_string()), want.to_string(), "{claim}");
        let Call::Redis { args } = &cap.effects[0].call else { unreachable!() };
        assert_eq!(norm(args[1].as_text().unwrap()), "tok_*", "{claim}");
    }
}

#[test]
fn the_scanner_agrees_with_the_shared_cases() {
    let redactor = Redactor::new(&[], &[]);
    let cases: Vec<Vec<String>> = serde_json::from_str(SECRETS).unwrap();
    for case in cases {
        let mut text = case[0].replace('~', "");
        redactor.text(&mut text);
        assert_eq!(text, case[1].replace('~', ""), "{:?}", case[0]);
    }
}
