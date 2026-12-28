use regex::Regex;
use reproit_engine::{Redactor, masked_inbound};
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, Reply};

use crate::common::{SECRETS, capture, http, http_call, pg, redis};

const PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJB\n-----END RSA PRIVATE KEY-----"; // private-scan: allow (fake test fixture)
const MASK: &str = "[REDACTED]";
const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln";

/// The text with each placeholder written as `tok_*`, since the key is new for each capture.
fn norm(text: &str) -> String {
    Regex::new("tok_[0-9a-f]{16}").unwrap().replace_all(text, "tok_*").into_owned()
}

fn placeholders(text: &str) -> Vec<String> {
    let re = Regex::new("tok_[0-9a-f]{16}").unwrap();
    re.find_iter(text).map(|m| m.as_str().to_owned()).collect()
}

fn json(cap: &Capture) -> String {
    String::from_utf8(cap.to_json().unwrap()).unwrap()
}

#[test]
fn text_bodies_get_placeholders_for_blocked_fields_and_secret_patterns() {
    // (input, reply body after redaction, header value after redaction)
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{"user":{"Pass-Word":"x","name":"n"},"items":[{"api_key":"k"}],"n":1}"#,
            r#"{"user":{"Pass-Word":"tok_*","name":"n"},"items":[{"api_key":"tok_*"}],"n":1}"#,
            r#"{"user":{"Pass-Word":"tok_*","name":"n"},"items":[{"api_key":"tok_*"}],"n":1}"#,
        ),
        (
            r#"{"cookieConsent":true,"cookies":{"sid":"v1"},"headers":{"Cookie":"sid=v1; b=v2"}}"#,
            r#"{"cookieConsent":true,"cookies":{"sid":"tok_*"},"headers":{"Cookie":"sid=tok_*; b=tok_*"}}"#,
            r#"{"cookieConsent":true,"cookies":{"sid":"v1"},"headers":{"Cookie":"sid=v1; b=v2"}}"#,
        ),
        (
            r#"{"cookie":"bare","set-cookie":["a=1; Path=/"]}"#,
            r#"{"cookie":"tok_*","set-cookie":["a=tok_*; Path=/"]}"#,
            r#"{"cookie":"bare","set-cookie":["a=1; Path=/"]}"#,
        ),
        (r#"{"pin_code":1234}"#, r#"{"pin_code":"tok_*"}"#, r#"{"pin_code":1234}"#),
        ("auth Bearer abc.def-1", "auth Bearer tok_*", "auth Bearer tok_*"),
        (&format!("t={JWT} end"), "t=tok_* end", "t=tok_* end"),
        ("key AKIAIOSFODNN7EXAMPLE end", "key tok_* end", "key tok_* end"), // private-scan: allow (fake test fixture)
        ("sk_live_abcdefghij1234", "tok_*", "tok_*"),
        ("use sk-proj-abcdefgh12345", "use tok_*", "use tok_*"),
        (PEM, "tok_*", "tok_*"),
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
        let Reply::Http { headers, body: Body::Text(reply), .. } = &cap.effects[0].reply else {
            panic!()
        };
        assert_eq!(norm(reply), *body, "{input}");
        assert_eq!(norm(&headers[0].1), *header, "{input}");
    }
    let mut notice = format!("Bearer {JWT}");
    redactor.text(&mut notice);
    assert_eq!(notice, "Bearer [REDACTED]");
}

#[test]
fn blocked_headers_keep_their_shape_case_insensitively() {
    let cases = [
        ("Authorization", "Basic dXNlcjpw", "Basic tok_*"),
        ("COOKIE", "sid=1; lang=en", "sid=tok_*; lang=tok_*"),
        ("set-cookie", "sid=1; HttpOnly", "sid=tok_*; HttpOnly"),
        ("X-Api-Key", "k1", "tok_*"),
        ("X-Tenant-Secret", "t1", "tok_*"),
        ("x-request-id", "r-1", "r-1"),
    ];
    let redactor = Redactor::new(&["x-tenant-secret".to_owned()], &[]);
    for (name, value, want) in cases {
        let mut cap = capture(vec![http("http://api/x", &[(name, value)], "")], vec![], vec![]);
        redactor.redact(&mut cap);
        let Call::Http { headers, .. } = &cap.effects[0].call else { panic!() };
        assert_eq!(norm(&headers[0].1), want, "{name}");
    }
}

#[test]
fn an_inbound_token_gets_one_placeholder_in_every_call_and_keys_follow() {
    // A session lookup by the inbound token must replay: the app gets the placeholder in the
    // request and sends it to Postgres and Redis, so those calls must hold it too.
    let token = "sess-4f9a1c2e7b";
    let effects = vec![
        pg("SELECT user_id FROM sessions WHERE token = $1", token),
        redis(&["GET", &format!("session:{token}")], "$1\r\n7\r\n"),
        Effect::new(
            http_call(&format!("http://auth/check?t={token}"), &[], token),
            Reply::Http { status: 200, headers: vec![], body: Body::default(), trailers: vec![] },
        ),
    ];
    let mut cap = capture(effects.clone(), vec![], vec![]);
    cap.request.headers = vec![
        ("authorization".to_owned(), format!("Bearer {token}")),
        ("cookie".to_owned(), format!("sid={JWT}")),
    ];
    cap.request.body = Body::Text(r#"{"email":"a@example.com","password":"hunter2"}"#.to_owned());
    let exact = cap.clone();
    assert!(!masked_inbound(&exact));
    Redactor::new(&[], &[]).redact(&mut cap);
    let text = json(&cap);
    for secret in [token, JWT, "hunter2"] {
        assert!(!text.contains(secret), "{secret} stored");
    }
    let auth = &cap.request.headers[0].1;
    let tok = auth.strip_prefix("Bearer ").unwrap();
    assert_eq!(placeholders(&text).iter().filter(|p| *p == tok).count(), 5, "{text}");
    assert_ne!(placeholders(&cap.request.headers[1].1), [tok.to_owned()]);
    for (got, before) in cap.effects.iter().zip(&effects) {
        got.validate().unwrap();
        assert_ne!(got.key, before.key);
    }
    assert!(masked_inbound(&cap));
    // Another capture gets another key, so placeholders never link captures.
    let mut again = exact.clone();
    Redactor::new(&[], &[]).redact(&mut again);
    assert!(!json(&again).contains(tok));
    let mut kept = exact.clone();
    Redactor::new(&[], &[]).keep_inbound().redact(&mut kept);
    assert_eq!((&kept.request, &kept.effects[..2]), (&exact.request, &effects[..2]));
}

#[test]
fn config_secrets_in_keyed_fields_and_wire_bytes_stay_exact() {
    // The app sends its own config secrets again in replay, so a keyed field keeps them.
    let secret = r#"{"password":"p","k":"AKIAIOSFODNN7EXAMPLE"}"#; // private-scan: allow (fake test fixture)
    let mut wire = redis(&["GET", "k"], "Bearer abc");
    wire.reply = Reply::Redis { wire: Body::Text("Bearer abc".to_owned()) };
    let cases: Vec<(&str, Effect)> = vec![
        (
            "http call body",
            Effect::new(
                http_call("http://api/login", &[("authorization", "x")], secret),
                Reply::Http {
                    status: 200,
                    headers: vec![],
                    body: Body::default(),
                    trailers: vec![],
                },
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
            match (&got.call, &effect.call) {
                (Call::Http { body, headers, .. }, Call::Http { body: before, .. }) => {
                    assert_eq!(body, before, "{name}");
                    assert_eq!(norm(&headers[0].1), "tok_*", "{name}");
                }
                (call, before) => assert_eq!(call, before, "{name}"),
            }
            if !matches!(got.reply, Reply::Http { .. }) {
                assert_eq!(got.reply, effect.reply, "{name}");
            }
        }
    }
}

/// A key that the client sent comes back in the error text and the assert reason. The outcome
/// reaches Cloud and notices in clear, so it must lose the key, also with an exact inbound.
#[test]
fn outcome_text_loses_the_secrets_found_in_the_capture() {
    let key = "7c1f9a2b4d6e8f00";
    for redactor in [Redactor::new(&[], &[]), Redactor::new(&[], &[]).keep_inbound()] {
        let mut c = capture(vec![], vec![], vec![]);
        c.request.headers.push(("x-api-key".to_owned(), key.to_owned()));
        let message = format!("Unauthorized: unknown key {key}, Bearer abcdefgh1");
        let frame = Some(format!("auth.js:{key}"));
        c.outcome.error = Some(reproit_record::ErrorIdentity { kind: "E".into(), message, frame });
        c.outcome.capture_reason = Some(format!("bad key {key}"));
        redactor.redact(&mut c);
        let error = c.outcome.error.as_ref().unwrap();
        let reason = c.outcome.capture_reason.as_deref().unwrap();
        assert_eq!(norm(&error.message), "Unauthorized: unknown key tok_*, Bearer tok_*");
        assert_eq!(norm(error.frame.as_deref().unwrap()), "auth.js:tok_*");
        assert_eq!(norm(reason), "bad key tok_*");
        let meta = reproit_capsule::metadata(&redactor, &c).to_string();
        assert!(!meta.contains(key) && !meta.contains("abcdefgh1"), "{meta}");
    }
}

#[test]
fn mask_call_hides_secrets_of_a_shown_call_and_keeps_the_rest() {
    let redactor = Redactor::new(&[], &["pin".to_owned()]);
    let headers = [("Cookie", "sid=s1; lang=en"), ("X-Api-Key", "k1"), ("x-request-id", "r-1")];
    let body = r#"{"password":"p1","pin":7,"user":"u"}"#;
    let mut call = http_call("http://api/x?token=t1&page=2", &headers, body);
    redactor.mask_call(&mut call);
    let Call::Http { url, headers, body, .. } = &call else { panic!() };
    assert_eq!(url, "http://api/x?token=[REDACTED]&page=2");
    let values: Vec<&str> = headers.iter().map(|(_, v)| v.as_str()).collect();
    assert_eq!(values, ["sid=[REDACTED]; lang=[REDACTED]", "[REDACTED]", "r-1"]);
    let body = body.as_text().unwrap();
    assert_eq!(body, r#"{"password":"[REDACTED]","pin":"[REDACTED]","user":"u"}"#);
    // Free text and form bodies of the other protocols.
    let mut pg = pg(&format!("SELECT 1 /* {JWT} */"), "password=p1&n=2").call;
    redactor.mask_call(&mut pg);
    let Call::Postgres { steps } = &pg else { panic!() };
    assert_eq!(steps[0].sql, "SELECT 1 /* [REDACTED] */");
    assert_eq!(
        steps[0].params[0].as_ref().and_then(Body::as_text),
        Some("password=[REDACTED]&n=2")
    );
    let mut redis = redis(&["GET", "sk_live_abcdefghij1234"], "").call;
    redactor.mask_call(&mut redis);
    assert_eq!(
        redis,
        Call::Redis { args: vec![Body::Text("GET".into()), Body::Text(MASK.into())] }
    );
}

/// Each free-text secret class, in a notice, in a diverged call, and in Cloud metadata. The
/// canaries carry no real key shape, so the leak check reads only the CANARY marker.
#[test]
fn free_text_secret_classes_are_masked_in_text_shown_calls_and_cloud_metadata() {
    let redactor = Redactor::new(&[], &[]);
    let mut text = SECRETS.join(" and ");
    redactor.text(&mut text);
    assert!(!text.contains("CANARY"), "{text}");
    let mut call = http_call("http://api/x?password=CANARYHHHH8888", &[], &SECRETS.join("&"));
    redactor.mask_call(&mut call);
    let shown = format!("{call:?}");
    assert!(!shown.contains("CANARY"), "{shown}");
    let mut cap = capture(Vec::new(), Vec::new(), Vec::new());
    cap.name = Some(SECRETS.join(" "));
    let error = ErrorIdentity { kind: "E".into(), message: SECRETS.join(" "), frame: None };
    cap.outcome.error = Some(error);
    let meta = reproit_capsule::metadata(&redactor, &cap).to_string();
    assert!(!meta.contains("CANARY"), "{meta}");
}

/// A value that `record_value` read is given to the app in replay like a reply, so its secrets
/// get placeholders in the saved capture, and the calls the app made with them follow.
#[test]
fn recorded_values_lose_their_secrets_and_calls_follow() {
    let key = "sk_test_abcdefgh12345";
    let value = serde_json::json!({
        "user": "ada",
        "password": "hunter2",
        "notes": [format!("stripe {key}"), "login password=s3cr3t-value&x=1", 7],
    });
    let mut c = capture(vec![pg("SELECT * FROM keys WHERE k = $1", key)], vec![], vec![]);
    // A key from the inbound request that the app cached also leaves the value.
    let inbound = "7c1f9a2b4d6e8f00";
    c.request.headers.push(("x-api-key".to_owned(), inbound.to_owned()));
    let cached = serde_json::json!([format!("cached {inbound}")]);
    c.ticks.values.insert("config".to_owned(), vec![value, serde_json::json!(null), cached]);
    Redactor::new(&[], &[]).redact(&mut c);
    let saved = json(&c);
    for secret in [key, "hunter2", "s3cr3t-value", inbound] {
        assert!(!saved.contains(secret), "{secret} in {saved}");
    }
    let values = &c.ticks.values["config"];
    assert_eq!(values[0]["user"], "ada");
    assert_eq!(values[1], serde_json::Value::Null);
    assert_eq!(norm(values[2][0].as_str().unwrap()), "cached tok_*");
    let notes = &values[0]["notes"];
    assert_eq!(norm(notes[0].as_str().unwrap()), "stripe tok_*");
    assert_eq!(norm(notes[1].as_str().unwrap()), "login password=tok_*&x=1");
    let Call::Postgres { steps } = &c.effects[0].call else { panic!() };
    let Some(Body::Text(param)) = &steps[0].params[0] else { panic!() };
    assert_eq!(placeholders(param), placeholders(notes[0].as_str().unwrap()));
}

/// Replay gives recorded auth claims to the app, which compares them, so a value under a secret
/// name stays in the claims and leaves every other part. Secret patterns leave the claims too.
/// A failed verification stays null.
#[test]
fn recorded_auth_claims_keep_named_values_and_lose_patterns() {
    let mut c = capture(vec![], vec![], vec![]);
    let claims = serde_json::json!({
        "sub": "u1",
        "refresh_token": "claim-refresh-0001",
        "note": "key sk_live_claimnote0002",
    });
    c.ticks.auth = vec![claims, serde_json::Value::Null];
    c.outcome.capture_reason = Some("no session claim-refresh-0001".to_owned());
    Redactor::new(&[], &[]).redact(&mut c);
    let saved = json(&c);
    assert!(!saved.contains("sk_live_claimnote0002"), "{saved}");
    let auth = &c.ticks.auth;
    assert_eq!(auth[0]["refresh_token"], "claim-refresh-0001");
    let reason = c.outcome.capture_reason.as_deref().unwrap();
    assert!(!reason.contains("claim-refresh-0001"), "{reason}");
    assert_eq!((&auth[0]["sub"], &auth[1]), (&serde_json::json!("u1"), &serde_json::Value::Null));
    assert_eq!(norm(auth[0]["note"].as_str().unwrap()), "key tok_*");
}

/// One search of the whole body per secret takes seconds for 40,000 of them, on a worker
/// thread that also relays traffic.
#[test]
fn many_secrets_are_replaced_everywhere_in_one_pass() {
    let items: Vec<_> =
        (0..40_000).map(|n| format!(r#"{{"token":"token-value-{n:06}"}}"#)).collect();
    let body = format!("[{},\"see token-value-000007\"]", items.join(","));
    let mut cap = capture(vec![http("http://api/x", &[], &body)], vec![], vec![]);
    let start = std::time::Instant::now();
    Redactor::new(&[], &[]).redact(&mut cap);
    let took = start.elapsed();
    let Reply::Http { body: Body::Text(reply), .. } = &cap.effects[0].reply else { panic!() };
    assert!(!reply.contains("token-value-"));
    let tokens = placeholders(reply);
    assert_eq!((tokens.len(), &tokens[40_000]), (40_001, &tokens[7]));
    assert!(took.as_secs() < 10, "{took:?}");
}
