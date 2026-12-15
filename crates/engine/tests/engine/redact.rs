use reproit_engine::{Redactor, masked_inbound};
use reproit_record::{Body, Call, Effect, Reply};

use crate::common::{capture, http, http_call, pg, redis};

const PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJB\n-----END RSA PRIVATE KEY-----"; // private-scan: allow (fake test fixture)

#[test]
fn text_bodies_lose_blocked_fields_and_secret_patterns() {
    // (input, body after redaction, header value after redaction)
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{"user":{"Pass-Word":"x","name":"n"},"items":[{"api_key":"k"}],"n":1}"#,
            r#"{"items":[{"api_key":"[REDACTED]"}],"n":1,"user":{"Pass-Word":"[REDACTED]","name":"n"}}"#,
            r#"{"user":{"Pass-Word":"x","name":"n"},"items":[{"api_key":"k"}],"n":1}"#,
        ),
        (r#"{"pin_code":"1234"}"#, r#"{"pin_code":"[REDACTED]"}"#, r#"{"pin_code":"1234"}"#),
        ("auth Bearer abc.def-1", "auth Bearer [REDACTED]", "auth Bearer [REDACTED]"),
        ("t=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln end", "t=[REDACTED] end", "t=[REDACTED] end"),
        ("key AKIAIOSFODNN7EXAMPLE end", "key [REDACTED] end", "key [REDACTED] end"), // private-scan: allow (fake test fixture)
        ("sk_live_abcdefghij1234", "[REDACTED]", "[REDACTED]"),
        ("use sk-proj-abcdefgh12345", "use [REDACTED]", "use [REDACTED]"),
        (PEM, "[REDACTED]", "[REDACTED]"),
        (
            "hello task-1234567890 {not json",
            "hello task-1234567890 {not json",
            "hello task-1234567890 {not json",
        ),
    ];
    let redactor = Redactor::new(&[], &["pinCode".to_owned()]);
    for (input, body, header) in cases {
        let mut cap =
            capture(vec![http("http://api/x", &[("x-note", input)], input)], vec![], vec![]);
        redactor.redact(&mut cap);
        let Reply::Http { headers, body: reply, .. } = &cap.effects[0].reply else { panic!() };
        assert_eq!(*reply, Body::Text((*body).to_owned()), "{input}");
        assert_eq!(headers[0].1, *header, "{input}");
    }
}

#[test]
fn blocked_headers_are_masked_case_insensitively() {
    let cases = [
        ("Authorization", "Basic dXNlcjpw", "[REDACTED]"),
        ("COOKIE", "sid=1", "[REDACTED]"),
        ("set-cookie", "sid=1; HttpOnly", "[REDACTED]"),
        ("X-Api-Key", "k1", "[REDACTED]"),
        ("x-amz-security-token", "tok", "[REDACTED]"),
        ("X-Tenant-Secret", "t1", "[REDACTED]"),
        ("x-request-id", "r-1", "r-1"),
    ];
    let redactor = Redactor::new(&["x-tenant-secret".to_owned()], &[]);
    for (name, value, want) in cases {
        let mut cap = capture(vec![http("http://api/x", &[(name, value)], "")], vec![], vec![]);
        redactor.redact(&mut cap);
        let Call::Http { headers, .. } = &cap.effects[0].call else { panic!() };
        assert_eq!(headers[0].1, want, "{name}");
    }
}

#[test]
fn inbound_request_is_redacted_unless_kept_and_the_mask_is_seen() {
    // Replay sends the recorded request to the app again. A masked bearer token made the app
    // answer 401, so replay must see the mask, and `[redact] inbound = false` keeps it exact.
    let headers = vec![
        ("authorization".to_owned(), "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln".to_owned()),
        ("cookie".to_owned(), "sid=1".to_owned()),
    ];
    let body = Body::Text(r#"{"email":"a@example.com","password":"p"}"#.to_owned());
    let mut cap = capture(vec![], vec![], vec![]);
    cap.request.headers.clone_from(&headers);
    cap.request.body = body.clone();
    let mut masked = cap.clone();
    assert!(!masked_inbound(&cap));
    let redactor = Redactor::new(&["cookie".to_owned()], &["email".to_owned()]);
    redactor.clone().redact(&mut masked);
    assert_eq!(masked.request.headers[0].1, "[REDACTED]");
    assert!(masked_inbound(&masked));
    redactor.keep_inbound().redact(&mut cap);
    assert_eq!((cap.request.headers, cap.request.body), (headers, body));
}

#[test]
fn call_bodies_params_args_and_wire_stay_byte_exact() {
    let secret = r#"{"password":"p","k":"AKIAIOSFODNN7EXAMPLE"}"#; // private-scan: allow (fake test fixture)
    let mut wire = redis(&["GET", "k"], "Bearer abc");
    wire.reply = Reply::Redis { wire: Body::Text("Bearer abc".to_owned()) };
    let cases: Vec<(&str, Effect)> = vec![
        (
            "http call body",
            Effect::new(
                http_call("http://api/login", &[("authorization", "x")], secret),
                Reply::Http { status: 200, headers: vec![], body: Body::default() },
            ),
        ),
        ("pg param", pg("SELECT 1 WHERE t = $1", "Bearer abcdef")),
        (
            "redis args and wire",
            redis(&["SET", "AKIAIOSFODNN7EXAMPLE", "sk_live_abcdefghij1234"], "Bearer abc"), // private-scan: allow (fake test fixture)
        ),
        ("support redis", wire),
    ];
    let redactor = Redactor::new(&[], &[]);
    for (name, effect) in cases {
        let mut cap = capture(vec![effect.clone()], vec![effect.clone()], vec![effect.clone()]);
        redactor.redact(&mut cap);
        for got in cap.effects.iter().chain(&cap.boot).chain(&cap.support) {
            assert_eq!(got.key, effect.key, "{name}");
            got.validate().unwrap();
            assert_eq!(cap.to_json().map(drop), Ok(()), "{name}");
            match (&got.call, &effect.call) {
                (Call::Http { body, headers, .. }, Call::Http { body: before, .. }) => {
                    assert_eq!(body, before, "{name}");
                    assert_eq!(headers[0].1, "[REDACTED]", "{name}");
                }
                (call, before) => assert_eq!(call, before, "{name}"),
            }
            if !matches!(got.reply, Reply::Http { .. }) {
                assert_eq!(got.reply, effect.reply, "{name}");
            }
        }
    }
}
